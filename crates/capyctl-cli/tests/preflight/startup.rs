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
    file.set_permissions(fs::Permissions::from_mode(mode)).unwrap();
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
                    // dup shares the directory offset, so rewind each snapshot.
                    assert_eq!(
                        unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET) },
                        0
                    );
                    let directory =
                        unsafe { libc::fdopendir(file.try_clone().unwrap().into_raw_fd()) };
                    assert!(!directory.is_null());
                    loop {
                        let entry = unsafe { libc::readdir(directory) };
                        if entry.is_null() {
                            break;
                        }
                        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
                        if !matches!(name, b"." | b"..") {
                            names.push((name.to_vec(), unsafe { (*entry).d_ino }));
                        }
                    }
                    assert_eq!(unsafe { libc::closedir(directory) }, 0);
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
    let mut command = support::capyctl();
    command
        .env("CAPYCTL_STATE_DIR", root)
        .env("HOME", parent)
        .env("XDG_CONFIG_HOME", parent.join("legacy"))
        .env("XDG_STATE_HOME", parent.join("xdg-state"))
        .env("XDG_DATA_HOME", parent.join("xdg-data"))
        .env("XDG_CACHE_HOME", parent.join("xdg-cache"))
        .env("TMPDIR", parent)
        .env("CAPYCTL_INFERENCE_ADDR", support::process::free_address())
        .env("CAPYCTL_MANAGEMENT_ADDR", support::process::free_address());
    command
}

pub(super) fn run(command: &mut Command, role: &str, expected: i32, error_code: Option<&str>) {
    command
        .args(["start", role, "--format", "json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
                let is_ready = serde_json::from_str::<Value>(&line)
                    .is_ok_and(|value| value["role"] == role);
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
            let required = u32::from_str_radix(repair["required_mode"].as_str().unwrap(), 8).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, current, "{value}");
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
            capabilities[0] &= !(1 << 3); // CAP_FOWNER, effective low word.
            if libc::syscall(libc::SYS_capset, &header, capabilities.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
