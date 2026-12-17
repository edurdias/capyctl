use super::*;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::FileExt;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Instant;

pub(super) struct RestrictedMode(fs::File);

impl Drop for RestrictedMode {
    fn drop(&mut self) {
        self.0
            .set_permissions(fs::Permissions::from_mode(0o700))
            .unwrap();
    }
}

pub(super) fn restrict(path: &Path, mode: u32) -> RestrictedMode {
    let file = fs::File::open(path).unwrap();
    file.set_permissions(fs::Permissions::from_mode(mode))
        .unwrap();
    RestrictedMode(file)
}

type TreeSnapshot = BTreeMap<PathBuf, (Entry, Vec<(Vec<u8>, u64)>)>;

// Open before restricting directory modes. Retained read descriptors let the
// assertion inspect the entire fixture without chmod'ing it just to snapshot.
pub(super) struct Snapshot(BTreeMap<PathBuf, fs::File>);

impl Snapshot {
    pub(super) fn open(parent: &Path) -> Self {
        Self(
            tree(parent)
                .into_keys()
                .map(|path| {
                    let file = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW)
                        .open(&path)
                        .unwrap();
                    (path, file)
                })
                .collect(),
        )
    }

    pub(super) fn read(&self) -> TreeSnapshot {
        self.0
            .iter()
            .map(|(path, file)| {
                let metadata = file.metadata().unwrap();
                let mut hash = Vec::new();
                let mut names = Vec::new();
                if metadata.is_file() {
                    let mut bytes = vec![0; metadata.len() as usize];
                    file.read_exact_at(&mut bytes, 0).unwrap();
                    hash = Sha256::digest(bytes).to_vec();
                } else if metadata.is_dir() {
                    // Dir's iterator rewinds the shared description when done.
                    let mut directory = nix::dir::Dir::from(file.try_clone().unwrap()).unwrap();
                    for entry in directory.iter() {
                        let entry = entry.unwrap();
                        let name = entry.file_name().to_bytes();
                        if !matches!(name, b"." | b"..") {
                            names.push((name.to_vec(), entry.ino()));
                        }
                    }
                    names.sort();
                }
                (
                    path.clone(),
                    (
                        Entry {
                            mode: metadata.mode(),
                            uid: metadata.uid(),
                            gid: metadata.gid(),
                            links: metadata.nlink(),
                            inode: metadata.ino(),
                            dev: metadata.dev(),
                            size: metadata.len(),
                            mtime: (metadata.mtime(), metadata.mtime_nsec()),
                            atime: (metadata.atime(), metadata.atime_nsec()),
                            ctime: (metadata.ctime(), metadata.ctime_nsec()),
                            hash,
                        },
                        names,
                    ),
                )
            })
            .collect()
    }
}

pub(super) fn invocation(parent: &Path, root: &Path, _role: &str) -> Command {
    let mut command = support::keystone();
    command
        .env("KEYSTONE_STATE_DIR", root)
        .env("HOME", parent)
        .env("XDG_CONFIG_HOME", parent.join("legacy"))
        .env("XDG_STATE_HOME", parent.join("xdg-state"))
        .env("XDG_DATA_HOME", parent.join("xdg-data"))
        .env("XDG_CACHE_HOME", parent.join("xdg-cache"))
        .env("TMPDIR", parent)
        .env("KEYSTONE_INFERENCE_ADDR", support::process::free_address())
        .env("KEYSTONE_MANAGEMENT_ADDR", support::process::free_address());
    command
}

pub(super) fn run(command: &mut Command, role: &str, expected: i32, error_code: Option<&str>) {
    command
        .args(["start", role, "--format", "json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if role == "server" {
        // Issue #423: the server template binds its bootstrap listener to a
        // fixed address as well, so a second server started at the same
        // moment anywhere on the machine made this start fail to listen.
        for listener in ["bootstrap", "control"] {
            command.args([
                "--set",
                &format!(
                    "listeners.{listener}.bind={}",
                    support::process::free_address()
                ),
            ]);
        }
    }
    let mut child = support::process::Guarded::spawn(command);
    let (send, lines) = mpsc::channel();
    let readers: Vec<_> = [
        child
            .child()
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .child()
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .map(|pipe| {
        let send = send.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe.unwrap()).lines() {
                send.send(line.unwrap()).unwrap();
            }
        })
    })
    .collect();
    drop(send);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut output = Vec::new();
    let mut ready = false;
    loop {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                let is_ready =
                    serde_json::from_str::<Value>(&line).is_ok_and(|value| value["role"] == role);
                output.push(line);
                if is_ready {
                    assert_eq!(expected, 0, "refused fixture reached ready: {output:?}");
                    ready = true;
                    child.signal(libc::SIGTERM);
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(error) => panic!("start never completed: {error}; {output:?}"),
        }
    }
    let status = child.exit_within(Duration::from_secs(5), "model-free role startup/shutdown");
    for reader in readers {
        reader.join().unwrap();
    }
    output.extend(lines.try_iter());
    assert_eq!(ready, expected == 0, "{output:?}");
    assert_eq!(status.code(), Some(expected), "{output:?}");
    if let Some(code) = error_code {
        assert!(
            output
                .iter()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|value| value["code"] == code),
            "missing startup error {code}: {output:?}"
        );
    }
}

// Startup uses ordinary configuration reads; unlike preflight it does not
// promise to preserve atime. Every other inode and directory field must match.
pub(super) fn assert_no_startup_writes(before: &TreeSnapshot, after: &TreeSnapshot) {
    assert!(
        before.keys().eq(after.keys()),
        "startup changed tree entries"
    );
    for (path, (found, names)) in after {
        let (expected, old_names) = &before[path];
        assert_eq!(names, old_names, "{path:?}");
        assert_eq!(found.mode, expected.mode, "{path:?}");
        assert_eq!(found.uid, expected.uid, "{path:?}");
        assert_eq!(found.gid, expected.gid, "{path:?}");
        assert_eq!(found.links, expected.links, "{path:?}");
        assert_eq!(found.inode, expected.inode, "{path:?}");
        assert_eq!(found.dev, expected.dev, "{path:?}");
        assert_eq!(found.size, expected.size, "{path:?}");
        assert_eq!(found.mtime, expected.mtime, "{path:?}");
        assert_eq!(found.ctime, expected.ctime, "{path:?}");
        assert_eq!(found.hash, expected.hash, "{path:?}");
    }
}

pub(super) fn predictions(value: &Value) -> (Vec<PathBuf>, Vec<(PathBuf, u32)>) {
    let missing = value["path"]["would_need_creation"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| PathBuf::from(path.as_str().unwrap()))
        .collect::<Vec<_>>();
    let repairs = value["path"]["would_repair_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|repair| {
            let path = PathBuf::from(repair["path"].as_str().unwrap());
            let current = u32::from_str_radix(repair["current_mode"].as_str().unwrap(), 8).unwrap();
            let required =
                u32::from_str_radix(repair["required_mode"].as_str().unwrap(), 8).unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().mode() & 0o7777,
                current,
                "{value}"
            );
            assert_ne!(current, required, "{value}");
            (path, required)
        })
        .collect::<Vec<_>>();
    for path in &missing {
        assert!(!path.exists(), "{value}");
    }
    (missing, repairs)
}

pub(super) fn check_results(predictions: (Vec<PathBuf>, Vec<(PathBuf, u32)>)) {
    for path in predictions.0 {
        assert!(path.is_dir(), "startup did not create {}", path.display());
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o700);
    }
    for (path, required) in predictions.1 {
        assert_eq!(
            fs::metadata(&path).unwrap().mode() & 0o7777,
            required,
            "startup did not repair {}",
            path.display()
        );
    }
}

// The parent retains CAP_FOWNER for non-contaminating snapshots; only the
// inspecting CLI loses it, so O_NOATIME is genuinely refused for a foreign UID.
pub(super) fn without_fowner(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            #[repr(C)]
            struct Header {
                version: u32,
                pid: i32,
            }
            let mut header = Header {
                version: 0x2008_0522,
                pid: 0,
            };
            let mut capabilities = [0u32; 6];
            if libc::syscall(libc::SYS_capget, &mut header, capabilities.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Root exec can restore effective capabilities from its bounding
            // set. Remove FOWNER there and from all three credential sets.
            // SAFETY: these Linux ABI records live on the stack; only this
            // forked child's credentials change before exec.
            if libc::prctl(libc::PR_CAPBSET_DROP, 3 as libc::c_ulong, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for word in &mut capabilities[..3] {
                *word &= !(1 << 3); // effective, permitted and inheritable.
            }
            if libc::syscall(libc::SYS_capset, &header, capabilities.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
