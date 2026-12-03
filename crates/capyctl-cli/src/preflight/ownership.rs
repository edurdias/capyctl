//! Issue #360 / SPEC §13.2: observe the existing kernel flock, never acquire it.
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde_json::{json, Value};

use super::readonly::same;

fn proc_text(path: &str) -> io::Result<String> {
    // Resolve from a verified procfs descriptor without mount crossings, so a
    // masked /proc/locks is unknown, never an empty table or an atime read.
    let relative = path.strip_prefix("/proc/").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a procfs evidence path",
        )
    })?;
    let resolved;
    let relative = if let Some(suffix) = relative.strip_prefix("self/") {
        resolved = format!("{}/{suffix}", std::process::id());
        resolved.as_str()
    } else {
        relative
    };
    let mut text = String::new();
    super::readonly::proc_file(Path::new(relative))?.read_to_string(&mut text)?;
    Ok(text)
}

fn descriptor_mount_id(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
}

fn mount_device(text: &str, id: u64) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()?.parse::<u64>().ok()? != id {
            return None;
        }
        fields.next()?;
        let (major, minor) = fields.next()?.split_once(':')?;
        Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
    })
}

struct KernelIdentity {
    device: u64,
    subvolumes: bool,
}

fn kernel_identity(path: &Path, expected: &fs::Metadata) -> io::Result<KernelIdentity> {
    let file = super::readonly::path_file(path)?;
    if !same(expected, &file.metadata()?) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "controller lock changed while observing its filesystem",
        ));
    }
    let magic = super::readonly::filesystem_magic(&file)?;
    if !super::readonly::noatime_filesystem_supported(magic) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "kernel lock identity is not verified for this filesystem",
        ));
    }
    if magic & 0xffff_ffff != 0x9123_683e {
        return Ok(KernelIdentity {
            device: expected.dev(),
            subvolumes: false,
        });
    }
    // SPEC §13.2 / T04 T33: /proc/locks prints superblock s_dev, whereas
    // Btrfs stat() uses a per-subvolume device. fdinfo's mnt_id selects the
    // matching superblock device from mountinfo, without taking a lock.
    // Linux fs/locks.c lock_get_status and fs/proc_namespace.c show_mountinfo.
    let descriptor = proc_text(&format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let id = descriptor_mount_id(&descriptor).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "controller lock mount identity is unavailable",
        )
    })?;
    let device = mount_device(&proc_text("/proc/self/mountinfo")?, id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "controller lock mount device is unavailable",
        )
    })?;
    Ok(KernelIdentity {
        device,
        subvolumes: true,
    })
}

fn visible_flock(text: &str, dev: u64, inode: u64) -> Result<Option<Option<u32>>, ()> {
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let _id = words.next().ok_or(())?;
        let kind = words.next().ok_or(())?;
        // Blocked waiters do not hold a lock.
        if kind == "->" {
            continue;
        }
        let _advisory = words.next().ok_or(())?;
        let mode = words.next().ok_or(())?;
        let pid = words.next().ok_or(())?;
        let identity = words.next().ok_or(())?;
        let mut parts = identity.split(':');
        let major = u64::from_str_radix(parts.next().ok_or(())?, 16).map_err(|_| ())?;
        let minor = u64::from_str_radix(parts.next().ok_or(())?, 16).map_err(|_| ())?;
        let found_inode = parts.next().ok_or(())?.parse::<u64>().map_err(|_| ())?;
        if parts.next().is_some() {
            return Err(());
        }
        if kind == "FLOCK"
            && matches!(mode, "READ" | "WRITE")
            && found_inode == inode
            && major == libc::major(dev) as u64
            && minor == libc::minor(dev) as u64
        {
            return Ok(Some(pid.parse::<u32>().ok().filter(|pid| *pid != 0)));
        }
    }
    Ok(None)
}

fn complete_visibility() -> bool {
    // Since Linux 4.9, /proc/locks is filtered to the PID namespace of its
    // procfs mount. These are Linux's initial namespace inode numbers
    // (PROC_PID_INIT_INO / PROC_USER_INIT_INO). Anything else is deliberately
    // inconclusive, not a claim that a container has no outside controller.
    let namespace = |name: &str, inode| fs::metadata(name).is_ok_and(|m| m.ino() == inode);
    namespace("/proc/self/ns/pid", 0xEFFF_FFFC)
        && namespace("/proc/self/ns/user", 0xEFFF_FFFD)
        && proc_text("/proc/self/status").is_ok_and(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("NSpid:"))
                .is_some_and(|pids| {
                    let mut values = pids.split_whitespace();
                    values.next().and_then(|pid| pid.parse::<u32>().ok())
                        == Some(std::process::id())
                        && values.next().is_none()
                })
        })
}

pub(super) struct Observation {
    pub(super) value: Value,
    pub(super) refusal: Option<(&'static str, String)>,
    pub(super) exit: u8,
    lock: Option<fs::Metadata>,
    identity_available: bool,
    changed: bool,
}

impl Observation {
    pub(super) fn held(&self) -> bool {
        self.value["state"] == "held"
    }

    pub(super) fn observed_unheld(&self) -> bool {
        self.value["state"] == "observed_unheld"
    }

    pub(super) fn same_evidence(&self, other: &Self) -> bool {
        !self.changed
            && !other.changed
            && self.identity_available == other.identity_available
            && (match (&self.lock, &other.lock) {
                (Some(before), Some(after)) => same(before, after),
                (None, None) => true,
                _ => false,
            })
            && self.value == other.value
            && self.refusal == other.refusal
    }
}

fn unavailable(mut observation: Observation, error: io::Error) -> Observation {
    let failure = super::readonly::Failure::io(error);
    observation.exit = if failure.exit == 13 { 13 } else { 28 };
    observation.refusal = Some((
        if observation.exit == 13 {
            failure.code
        } else {
            "ownership_unavailable"
        },
        failure.detail,
    ));
    observation
}

pub(super) fn observe(path: &Path) -> Observation {
    let mut observation = Observation {
        value: json!({"state":"unknown"}),
        refusal: None,
        exit: 28,
        lock: None,
        identity_available: false,
        changed: false,
    };
    let unknown = |mut observation: Observation, code, detail: String| {
        if code == "ownership_changed" {
            observation.exit = 6;
        }
        observation.refusal = Some((code, detail));
        observation
    };
    observation.lock = match super::readonly::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return unavailable(observation, error),
    };
    observation.identity_available = true;
    let locks = match proc_text("/proc/locks") {
        Ok(locks) => locks,
        Err(error) => return unavailable(observation, error),
    };
    let identity = match observation.lock.as_ref() {
        Some(metadata) => match kernel_identity(path, metadata) {
            Ok(identity) => Some(identity),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
                ) =>
            {
                return unknown(
                    observation,
                    "ownership_changed",
                    format!(
                        "controller lock {} changed during observation: {error}",
                        path.display()
                    ),
                );
            }
            Err(error) => return unavailable(observation, error),
        },
        None => None,
    };
    let held = match observation
        .lock
        .as_ref()
        .zip(identity.as_ref())
        .map(|(metadata, identity)| visible_flock(&locks, identity.device, metadata.ino()))
        .transpose()
    {
        Ok(value) => value.flatten(),
        Err(()) => {
            return unknown(
                observation,
                "ownership_unavailable",
                "kernel lock information could not be parsed completely".into(),
            )
        }
    };
    observation.changed = match (observation.lock.as_ref(), super::readonly::metadata(path)) {
        (Some(before), Ok(after)) => !same(before, &after),
        (None, Err(error)) => error.kind() != io::ErrorKind::NotFound,
        _ => true,
    };
    // Btrfs inode numbers can repeat across subvolumes. A matching kernel
    // tuple is not enough to attribute that flock to this exact state root.
    if held.is_some()
        && identity
            .as_ref()
            .is_some_and(|identity| identity.subvolumes)
    {
        return unknown(
            observation,
            "ownership_unavailable",
            "kernel flock identity is ambiguous between filesystem subvolumes".into(),
        );
    }
    // Positive kernel evidence remains diagnostic truth even if the path
    // changes or procfs cannot establish complete visibility.
    if let Some(pid) = held {
        observation.exit = 6;
        observation.value = json!({"state":"held"});
        if let Some(pid) = pid {
            observation.value["pid"] = json!(pid);
        }
        observation.refusal = Some((
            "controller_owned",
            "a kernel flock is held on the existing controller lock inode".into(),
        ));
        return observation;
    }
    if observation.changed {
        return unknown(
            observation,
            "ownership_changed",
            "controller lock identity changed during observation".into(),
        );
    }
    if !complete_visibility() {
        return unknown(observation, "ownership_visibility_restricted", "kernel lock visibility is restricted or its completeness cannot be established in this namespace".into());
    }
    observation.value = json!({"state":"observed_unheld"});
    observation
}

#[cfg(test)]
mod tests {
    use super::*;

    // T04 T33: inode/device, not PID text or lock-file presence, is authority.
    #[test]
    fn kernel_records_match_identity_and_ignore_waiters() {
        let dev = libc::makedev(8, 3);
        assert_eq!(
            visible_flock("1: FLOCK ADVISORY WRITE 123 08:03:456 0 EOF\n", dev, 456),
            Ok(Some(Some(123)))
        );
        assert_eq!(
            visible_flock("1: FLOCK ADVISORY WRITE -1 08:03:456 0 EOF\n", dev, 456),
            Ok(Some(None))
        );
        assert_eq!(
            visible_flock("1: -> FLOCK ADVISORY WRITE 123 08:03:456 0 EOF\n", dev, 456),
            Ok(None)
        );
        assert_eq!(
            visible_flock("1: POSIX ADVISORY WRITE 123 08:03:456 0 1\n", dev, 456),
            Ok(None)
        );
        assert_eq!(
            visible_flock("1: FLOCK ADVISORY WRITE 123 08:03:457 0 EOF\n", dev, 456),
            Ok(None)
        );
        assert!(visible_flock("restricted", dev, 456).is_err());
    }

    // T04 T33: the kernel superblock device is not Btrfs's stat st_dev.
    #[test]
    fn mount_information_normalizes_subvolume_device_identity() {
        let id =
            descriptor_mount_id("pos:\t0\nflags:\t010000000\nmnt_id:\t73\nino:\t456\n").unwrap();
        let dev = mount_device("73 1 0:29 / / rw - btrfs none rw\n", id).unwrap();
        assert_eq!(dev, libc::makedev(0, 29));
        let record = "1: FLOCK ADVISORY WRITE 123 00:1d:456 0 EOF\n";
        assert_eq!(visible_flock(record, dev, 456), Ok(Some(Some(123))));
        assert_eq!(visible_flock(record, libc::makedev(0, 42), 456), Ok(None));
        assert_eq!(descriptor_mount_id("pos:\t0\n"), None);
        assert_eq!(mount_device("73 1 invalid / / rw\n", id), None);
        assert_eq!(mount_device("74 1 0:29 / / rw\n", id), None);
    }

    // T04 T33: equal labels alone cannot establish unchanged ownership.
    #[test]
    fn ownership_evidence_includes_pid_visibility_and_changes() {
        let observation = |value, refusal, changed| Observation {
            value,
            refusal,
            exit: 6,
            lock: None,
            identity_available: true,
            changed,
        };
        let unheld = observation(json!({"state":"observed_unheld"}), None, false);
        assert!(unheld.same_evidence(&unheld));
        assert!(!unheld.same_evidence(&observation(
            json!({"state":"observed_unheld"}),
            None,
            true,
        )));
        let held = observation(json!({"state":"held","pid":123}), None, false);
        assert!(held.held());
        assert!(!held.same_evidence(&observation(json!({"state":"held","pid":124}), None, false,)));
        let restricted = observation(
            json!({"state":"unknown"}),
            Some(("ownership_visibility_restricted", "restricted".into())),
            false,
        );
        assert!(!restricted.observed_unheld());
        assert!(!restricted.same_evidence(&observation(
            json!({"state":"unknown"}),
            Some(("ownership_unavailable", "inaccessible".into())),
            false,
        )));
        let mut unavailable_identity = observation(json!({"state":"observed_unheld"}), None, false);
        unavailable_identity.identity_available = false;
        assert!(!unheld.same_evidence(&unavailable_identity));
    }
}
