//! ADR 0044 §4: only owned process groups are stopped; uncertainty retains charges.
use super::{CommandPhase, Error, Job, Result, State};
use keystone_adapters::engine_log::{LOG_OMITTED_LINE_MARKER, LOG_TRUNCATION_MARKER};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

struct ProcStat {
    group: u32,
    start_ticks: u64,
    exited: bool,
}

fn read_stat(path: &Path) -> std::io::Result<ProcStat> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid process stat");
    // The command name can contain parentheses, whitespace or non-UTF-8 bytes.
    let stat = std::fs::read(path)?;
    let end = stat.iter().rposition(|b| *b == b')').ok_or_else(invalid)?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| invalid())?
        .split_ascii_whitespace();
    let state = fields.next().ok_or_else(invalid)?; // field 3
    let group = fields
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?; // field 5
    let start_ticks = fields
        .nth(16)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?; // field 22
    Ok(ProcStat {
        group,
        start_ticks,
        exited: matches!(state, "Z" | "X"),
    })
}

enum Leader {
    Live { group: u32 },
    Exited,
    Unverified,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Identity {
    pub pid: u32,
    pub start_ticks: u64,
    pub boot: String,
}
impl Identity {
    pub fn read(pid: u32) -> Result<Self> {
        let stat = read_stat(Path::new(&format!("/proc/{pid}/stat")))?;
        Ok(Self {
            pid,
            start_ticks: stat.start_ticks,
            boot: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                .trim()
                .into(),
        })
    }
    fn leader(&self) -> Result<Leader> {
        if self.pid == 0
            || self.pid > i32::MAX as u32
            || std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim() != self.boot
        {
            return Ok(Leader::Unverified);
        }
        match read_stat(Path::new(&format!("/proc/{}/stat", self.pid))) {
            Ok(stat) if stat.start_ticks != self.start_ticks => Ok(Leader::Unverified),
            Ok(stat) if stat.exited => Ok(Leader::Exited),
            Ok(stat) => Ok(Leader::Live { group: stat.group }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Leader::Exited),
            Err(e) => Err(e.into()),
        }
    }

    pub fn exited(&self) -> bool {
        matches!(self.leader(), Ok(Leader::Exited))
    }
}

/// ADR 0044 §4: recovery must not signal a reused PID or an unrelated group.
/// A pidfd binds the signal to the checked leader even if it exits between
/// inspection and delivery. A missing leader is not proof its group is empty.
pub fn kill_owned_group(identity: &Identity) -> Result<bool> {
    if identity.pid <= 1 || identity.pid > i32::MAX as u32 {
        return Err(Error::refuse("process_ownership_unknown"));
    }
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, identity.pid, 0u32) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(e.into())
        };
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if !matches!(identity.leader()?, Leader::Live { group } if group == identity.pid) {
        return Ok(false);
    }
    // Linux 6.9 added pidfd group delivery. On older kernels stop only the
    // identified leader; surviving group members still prevent release.
    const PIDFD_SIGNAL_PROCESS_GROUP: u32 = 1 << 2;
    let signal = |flags: u32| unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            flags,
        )
    };
    if signal(PIDFD_SIGNAL_PROCESS_GROUP) == 0 {
        return Ok(true);
    }
    let mut e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EINVAL) {
        if signal(0) == 0 {
            return Ok(true);
        }
        e = std::io::Error::last_os_error();
    }
    if e.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(e.into())
    }
}

pub fn group_present(pid: u32) -> Result<bool> {
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let stat = match read_stat(&entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if stat.group == pid && !stat.exited {
            return Ok(true);
        }
    }
    Ok(false)
}

pub struct Runner<'a> {
    pub job: &'a mut Job,
    pub dir: &'a super::safe_fs::Directory,
    pub cancel: Arc<AtomicBool>,
    pub lease: Option<Arc<nix::fcntl::Flock<std::fs::File>>>,
    pub deadline: Instant,
    pub scope: Option<PathBuf>,
    pub log: Vec<u8>,
    pub last_output: Vec<u8>,
}
impl Runner<'_> {
    pub fn control(&self) -> Result<super::safe_fs::Control> {
        Ok(super::safe_fs::Control::new(
            self.dir,
            self.cancel.clone(),
            self.deadline,
            self.lease.clone(),
        )?)
    }

    /// Never race a timeout against a blocking writer: it stops cooperatively,
    /// and retains the operation lock even if this async caller is dropped.
    pub async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&super::safe_fs::Control) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let control = self.control()?;
        tokio::task::spawn_blocking(move || {
            control.check()?;
            let result = work(&control);
            control.check()?;
            result
        })
        .await
        .map_err(|_| Error::refuse("blocking_worker_failed"))?
        .map_err(|error| match error {
            Error::Io(io) if matches!(io.to_string().as_str(), "cancelled" | "timeout") => {
                Error::refuse(io.to_string())
            }
            error => error,
        })
    }

    pub async fn run(
        &mut self,
        phase: CommandPhase,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.last_output.clear();
        if self.cancel.load(Ordering::Acquire)
            || self.dir.open_file(Path::new("cancel.request")).is_ok()
        {
            return Err(Error::refuse("cancelled"));
        }
        if Instant::now() >= self.deadline {
            return Err(Error::refuse("timeout"));
        }
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| Error::refuse("empty_argv"))?;
        self.job.command = Some(super::CommandDiagnostic {
            phase,
            program: super::diagnostic_program(program),
            exit_code: None,
            signal: None,
        });
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(env)
            .env("HOME", self.job.directory.join("home"))
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SPEC §15.3: no shell, no inherited credentials/configuration/preloads.
        // Death of the controlling process must not leave its direct child executing.
        let parent = std::process::id();
        let scope_procs = self
            .scope
            .as_ref()
            .map(|scope| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(scope.join("cgroup.procs"))
            })
            .transpose()?;
        unsafe {
            command.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::other("worker parent exited"));
                }
                if let Some(file) = &scope_procs {
                    // cgroup.procs accepts zero for the writing process. Attach
                    // before exec, not after upstream code has begun executing.
                    if libc::write(file.as_raw_fd(), b"0".as_ptr().cast(), 1) != 1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        // Journal the uncertain spawn window before creating any executable process.
        self.job.spawn_pending = true;
        super::persist(self.dir, self.job)?;
        let mut child = match keystone_launchers::subreaper::spawn_direct_with(|| {
            let child = command.spawn()?;
            Ok((child.id().expect("newly spawned child"), child))
        }) {
            Ok(child) => child,
            Err(error) => {
                self.job.spawn_pending = false;
                super::persist(self.dir, self.job)?;
                return Err(if error.kind() == std::io::ErrorKind::NotFound {
                    Error::refuse(format!(
                        "missing_prerequisite: {program}; make this tool available in the confirmed host tool directories, then preview and confirm again"
                    ))
                } else {
                    error.into()
                });
            }
        };
        let pid = child
            .id()
            .filter(|pid| {
                *pid > 1
                    && *pid <= i32::MAX as u32
                    // pre_exec made this unreaped child its group's leader.
                    && unsafe { libc::getpgid(*pid as i32) } == *pid as i32
            })
            .ok_or_else(|| Error::refuse("process_identity_unavailable"))?;
        let mut owned = OwnedGroup(Some(pid));
        let identity = match Identity::read(pid) {
            Ok(i) => i,
            Err(error) => {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
                // A wait can release the PID even if the future is dropped.
                owned.0 = None;
                if !tokio::time::timeout(Duration::from_secs(2), child.wait())
                    .await
                    .is_ok_and(|status| status.is_ok())
                {
                    return Err(Error::refuse("outcome_unknown"));
                }
                self.job.spawn_pending = false;
                super::persist(self.dir, self.job)?;
                return Err(error);
            }
        };
        self.job.process = Some(identity);
        self.job.spawn_pending = false;
        super::persist(self.dir, self.job)?;
        let out = CaptureTask(tokio::spawn(capture(
            child.stdout.take().expect("piped stdout"),
            self.job.home.clone(),
        )));
        let err = CaptureTask(tokio::spawn(capture(
            child.stderr.take().expect("piped stderr"),
            self.job.home.clone(),
        )));
        let mut failure = None;
        let disk_stop = Arc::new(AtomicBool::new(false));
        let mut next_disk_check = Instant::now();
        let mut disk_check: Option<tokio::task::JoinHandle<std::io::Result<u64>>> = None;
        // Observe exit without reaping, so the PID cannot be reused before
        // terminating helpers in the owned group.
        let observed_status = loop {
            match observe_exit(pid) {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    // No status and no longer an unreaped child: the numeric
                    // group is not ours to signal, even on drop.
                    owned.0 = None;
                    disk_stop.store(true, Ordering::Release);
                    return Err(Error::refuse("outcome_unknown"));
                }
                Err(e) => return Err(e.into()),
            }
            if self.cancel.load(Ordering::Acquire)
                || self.dir.open_file(Path::new("cancel.request")).is_ok()
            {
                failure = Some("cancelled");
            } else if Instant::now() >= self.deadline {
                failure = Some("timeout");
            } else {
                if disk_check
                    .as_ref()
                    .is_some_and(tokio::task::JoinHandle::is_finished)
                {
                    let bytes = disk_check
                        .take()
                        .expect("finished disk check")
                        .await
                        .map_err(|_| Error::refuse("disk_accounting_unknown"))??;
                    if bytes > self.job.limits.disk {
                        failure = Some("disk_limit");
                    }
                }
                if disk_check.is_none() && Instant::now() >= next_disk_check {
                    next_disk_check = Instant::now() + Duration::from_millis(250);
                    // Own the descriptor, not a path that can be swapped.
                    // Only one bounded filesystem walk is outstanding at a time.
                    let control = self.control()?;
                    let stop = disk_stop.clone();
                    disk_check = Some(tokio::task::spawn_blocking(move || {
                        control.dir.disk_bytes_controlled(&|| {
                            if stop.load(Ordering::Acquire) {
                                return Err(std::io::Error::other("disk_scan_stopped"));
                            }
                            control.check()
                        })
                    }));
                }
            }
            if failure.is_some() {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        // A build may fork helpers which outlive its leader. They remain owned.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
        if let Some(scope) = &self.scope {
            std::fs::write(scope.join("cgroup.kill"), "1")?;
        }
        // Wait before reaping: the unreused leader PID anchors the group while
        // SIGKILL propagates. A helper still exiting is not uncertain ownership.
        let stopped = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let group = group_present(pid)?;
                let scope = self
                    .job
                    .scope
                    .as_ref()
                    .map(|scope| scope.populated(&self.job.operation_id))
                    .transpose()?
                    .unwrap_or(false);
                if !group && !scope {
                    return Ok::<_, Error>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        if !matches!(stopped, Ok(Ok(()))) {
            failure = Some("outcome_unknown");
        }
        // Never signal a numeric group after wait() allows PID reuse.
        owned.0 = None;
        let waited = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .map_err(|_| Error::refuse("outcome_unknown"))?;
        let status = waited_status(waited, observed_status)?;
        for mut task in [out, err] {
            match tokio::time::timeout(Duration::from_secs(2), &mut task.0).await {
                Ok(Ok(bytes)) => {
                    append_window(&mut self.log, &bytes);
                    append_window(&mut self.last_output, &bytes);
                }
                _ => {
                    // CaptureTask aborts the reader instead of detaching it.
                    failure = Some("outcome_unknown");
                }
            }
        }
        disk_stop.store(true, Ordering::Release);
        if let Some(check) = disk_check {
            match check.await {
                Ok(Ok(bytes)) if bytes <= self.job.limits.disk => {}
                Ok(Ok(_)) => {
                    if failure != Some("outcome_unknown") {
                        failure = Some("disk_limit");
                    }
                }
                Ok(Err(error)) if error.to_string() == "disk_scan_stopped" => {}
                Ok(Err(error)) if error.to_string() == "cancelled" => {
                    if failure != Some("outcome_unknown") {
                        failure = Some("cancelled");
                    }
                }
                Ok(Err(error)) if error.to_string() == "timeout" => {
                    if failure != Some("outcome_unknown") {
                        failure = Some("timeout");
                    }
                }
                _ => failure = Some("outcome_unknown"),
            }
        }
        if failure != Some("outcome_unknown") {
            self.job.process = None;
        }
        self.job.spawn_pending = false;
        if let Some(command) = &mut self.job.command {
            command.exit_code = status.code();
            command.signal = status.signal();
        }
        super::persist(self.dir, self.job)?;
        self.dir.write(Path::new("build.log"), &self.log)?;
        if let Some(reason) = failure {
            return Err(Error::refuse(reason));
        }
        if let Some(scope) = &self.scope {
            let events = std::fs::read_to_string(scope.join("memory.events"))?;
            if events
                .lines()
                .any(|line| line.strip_prefix("oom_kill ").is_some_and(|n| n != "0"))
            {
                return Err(Error::refuse("oom"));
            }
        }
        if !status.success() {
            return Err(Error::refuse(format!("command_failed: {status}")));
        }
        Ok(())
    }
}

struct OwnedGroup(Option<u32>);
impl Drop for OwnedGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // The child has not been reaped while this guard is armed.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

const LOG_LIMIT: usize = keystone_adapters::engine_log::TAIL_DEFAULT_BYTES;

struct CaptureTask(tokio::task::JoinHandle<Vec<u8>>);
impl Drop for CaptureTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn append_window(output: &mut Vec<u8>, bytes: &[u8]) {
    let head = (LOG_LIMIT - LOG_TRUNCATION_MARKER.len()) / 2;
    let tail = LOG_LIMIT - LOG_TRUNCATION_MARKER.len() - head;
    output.extend_from_slice(bytes);
    if output.len() > LOG_LIMIT {
        let start = output.len() - tail;
        output.copy_within(start.., head + LOG_TRUNCATION_MARKER.len());
        output.truncate(LOG_LIMIT);
        output[head..head + LOG_TRUNCATION_MARKER.len()]
            .copy_from_slice(LOG_TRUNCATION_MARKER.as_bytes());
    }
}

async fn capture(mut pipe: impl AsyncRead + Unpin, home: PathBuf) -> Vec<u8> {
    let mut output = Vec::new();
    let mut line = Vec::new();
    let mut oversized = false;
    let mut chunk = [0u8; 4096];
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                redact(&line, oversized, &home, &mut output);
                line.clear();
                oversized = false;
            } else if line.len() < 8192 {
                line.push(byte);
            } else {
                oversized = true;
            }
        }
    }
    if !line.is_empty() || oversized {
        redact(&line, oversized, &home, &mut output);
    }
    output
}
fn redact(line: &[u8], oversized: bool, home: &Path, output: &mut Vec<u8>) {
    // Secret indicators may occur beyond the bounded line buffer. Never
    // preserve an unchecked fragment of an oversized line.
    if oversized {
        append_window(output, LOG_OMITTED_LINE_MARKER.as_bytes());
        return;
    }
    let text = String::from_utf8_lossy(line);
    let lower = text.to_ascii_lowercase();
    let text = if [
        "token",
        "password",
        "secret",
        "authorization",
        "credential",
        "http://",
        "https://",
    ]
    .iter()
    .any(|key| lower.contains(key))
    {
        "[redacted]".into()
    } else {
        keystone_adapters::engine_log::LogRedactor::new()
            .redact(&text)
            .replace(home.to_string_lossy().as_ref(), "/home/me")
    };
    append_window(output, text.as_bytes());
    append_window(output, b"\n");
}

pub fn terminal(state: State) -> bool {
    matches!(state, State::Installed | State::Failed | State::Cancelled)
}

fn waited_status(
    waited: std::io::Result<ExitStatus>,
    observed: Option<ExitStatus>,
) -> Result<ExitStatus> {
    match waited {
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
            observed.ok_or_else(|| Error::refuse("outcome_unknown"))
        }
        result => Ok(result?),
    }
}

fn observe_exit(pid: u32) -> std::io::Result<Option<ExitStatus>> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } == 0
        {
            break;
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    if unsafe { info.si_pid() } == 0 {
        return Ok(None);
    }
    let code = unsafe { info.si_status() };
    let raw = match info.si_code {
        libc::CLD_EXITED => code << 8,
        libc::CLD_KILLED => code,
        libc::CLD_DUMPED => code | 0x80,
        _ => return Err(std::io::Error::other("unexpected waitid exit status")),
    };
    Ok(Some(ExitStatus::from_raw(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test] // T57: retain setup and final failure, after redaction.
    async fn redacted_log_preserves_head_tail_and_marks_truncation() {
        let mut bytes = b"initial diagnostic\n".to_vec();
        for _ in 0..4000 {
            bytes.extend_from_slice(b"ordinary build progress\n");
        }
        bytes.extend_from_slice(b"token=do-not-retain\n/home/me/final failure\n");
        let log = capture(&bytes[..], PathBuf::from("/home/me")).await;
        assert!(log.len() <= LOG_LIMIT);
        assert!(log.starts_with(b"initial diagnostic\n"));
        assert!(log.ends_with(b"[redacted]\n/home/me/final failure\n"));
        assert!(log
            .windows(LOG_TRUNCATION_MARKER.len())
            .any(|w| w == LOG_TRUNCATION_MARKER.as_bytes()));
        assert!(!String::from_utf8_lossy(&log).contains("do-not-retain"));
    }

    #[tokio::test] // T57: unchecked long lines cannot expose secret fragments.
    async fn oversized_lines_are_redacted_and_disclose_lost_output() {
        let mut bytes = vec![b'x'; 9000];
        bytes.extend_from_slice(b"token=do-not-retain\nlast failure\n");
        let log = capture(&bytes[..], PathBuf::from("/home/me")).await;
        assert!(log.ends_with(b"last failure\n"));
        assert!(log
            .windows(LOG_OMITTED_LINE_MARKER.len())
            .any(|w| w == LOG_OMITTED_LINE_MARKER.as_bytes()));
        assert!(!String::from_utf8_lossy(&log).contains("do-not-retain"));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("build.log");
        std::fs::write(&path, &log).unwrap();
        for tail in [
            keystone_adapters::engine_log::read_tail(&path, LOG_LIMIT).unwrap(),
            keystone_adapters::engine_log::read_tail_file(
                std::fs::File::open(&path).unwrap(),
                LOG_LIMIT,
            )
            .unwrap(),
        ] {
            assert!(tail.truncated);
            assert!(tail.text.ends_with("last failure\n"));
            assert!(!tail.text.contains("do-not-retain"));
        }
    }

    #[test] // T57: an unreaped group leader is not a running build.
    fn exited_group_is_absent_before_and_after_reaping() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/usr/bin/false")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(pid > 1);
        let identity = Identity::read(pid).unwrap();
        let mut info = std::mem::MaybeUninit::uninit();
        // WNOWAIT keeps our own child as a zombie until the explicit wait.
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        let zombie_present = super::super::tracked_process_present(&identity);
        let observed = observe_exit(pid).unwrap();
        // WNOWAIT already recorded this nonzero exit. If another waiter
        // consumes it, ECHILD at the final wait must not turn it into success.
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
            pid as i32
        );
        let waited = child.wait().unwrap_err();
        assert_eq!(waited.raw_os_error(), Some(libc::ECHILD));
        assert_eq!(
            waited_status(Err(waited), observed).unwrap().code(),
            Some(1)
        );
        assert!(!kill_owned_group(&identity).unwrap());
        assert!(!zombie_present);
        assert!(!super::super::tracked_process_present(&identity));
    }

    #[tokio::test] // T57: setsid escapes standard-mode groups; never claim containment.
    async fn setsid_escape_remains_outside_the_original_group() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut command = Command::new("/usr/bin/python3");
        command.args([
            "-I", "-B", "-c",
            "import os,sys,time\nif os.fork()==0:\n os.setsid(); print(os.getpid(),flush=True); time.sleep(5); os._exit(0)\nsys.stdin.readline()\n",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut leader = command.spawn().unwrap();
        let identity = Identity::read(leader.id().unwrap()).unwrap();
        let mut output = BufReader::new(leader.stdout.take().unwrap());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), output.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let escaped = Identity::read(line.trim().parse().unwrap()).unwrap();
        let mut guard = OwnedGroup(Some(escaped.pid));
        let mut stale = escaped.clone();
        stale.start_ticks = stale.start_ticks.wrapping_add(1);
        assert!(!kill_owned_group(&stale).unwrap());
        assert!(matches!(escaped.leader().unwrap(), Leader::Live { .. }));
        leader
            .stdin
            .take()
            .unwrap()
            .write_all(b"exit\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), leader.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!group_present(identity.pid).unwrap());
        assert!(matches!(escaped.leader().unwrap(), Leader::Live { .. }));
        assert!(!kill_owned_group(&identity).unwrap());
        assert!(kill_owned_group(&escaped).unwrap());
        let stopped = tokio::time::timeout(Duration::from_secs(2), async {
            while group_present(escaped.pid).unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        guard.0 = None;
        stopped.unwrap();
    }

    #[test] // T57: isolate hostile parent variables from the parallel test runner.
    fn clean_environment_for_pip_git_and_venv_invocations() {
        const CHILD: &str = "KEYSTONE_ENGINE_INSTALL_ENV_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let test = format!(
                "{}::clean_environment_for_pip_git_and_venv_invocations",
                module_path!().split_once("::").unwrap().1
            );
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", &test, "--nocapture"])
                .env(CHILD, "1")
                .env("LD_PRELOAD", "")
                .env("LD_LIBRARY_PATH", "/nonexistent-fixture-library-path");
            for key in [
                "HOME",
                "LANG",
                "PATH",
                "PYTHONPATH",
                "PYTHONHOME",
                "VIRTUAL_ENV",
                "GIT_CONFIG_GLOBAL",
                "GIT_CONFIG_SYSTEM",
                "GIT_CONFIG_COUNT",
                "GIT_CONFIG_KEY_0",
                "GIT_CONFIG_VALUE_0",
                "GIT_ASKPASS",
                "GIT_SSH_COMMAND",
                "PIP_CONFIG_FILE",
                "PIP_INDEX_URL",
                "PIP_EXTRA_INDEX_URL",
                "PIP_TRUSTED_HOST",
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "NO_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
                "no_proxy",
                "HF_TOKEN",
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "GITHUB_TOKEN",
            ] {
                command.env(key, "hostile-parent-fixture");
            }
            let result = command.output().unwrap();
            assert!(
                result.status.success(),
                "isolated environment test failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            use std::os::unix::fs::PermissionsExt;
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("job");
            let dir = super::super::safe_fs::Directory::create(&path).unwrap();
            dir.create_dir(Path::new("home")).unwrap();
            dir.create_dir(Path::new("tools")).unwrap();
            // Instrument the tool boundary, not the inherited test process.
            // These executable shims observe pip/git/venv-shaped argv without
            // resolving packages, accessing the network or creating a real venv.
            let shim = b"#!/usr/bin/python3\nimport json,os,sys\nkind='git' if sys.argv[0].endswith('/git') else ('pip' if 'pip' in sys.argv else 'venv')\nwith open('environment-'+kind+'.json','w') as f: json.dump({'argv':sys.argv[1:],'env':dict(os.environ)},f)\n";
            for name in ["python", "git"] {
                let tool = path.join("tools").join(name);
                std::fs::write(&tool, shim).unwrap();
                std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let env = BTreeMap::from([
                ("PATH".into(), path.join("tools").to_string_lossy().into_owned()),
                ("PYTHONNOUSERSITE".into(), "1".into()),
                ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
                ("PIP_CONFIG_FILE".into(), "/dev/null".into()),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
                ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
                ("GIT_CONFIG_COUNT".into(), "0".into()),
                ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ]);
            let mut job = Job {
                schema_version: 1,
                operation_id: "environment-test".into(),
                spec_digest: "a".repeat(64),
                plan_digest: "b".repeat(64),
                directory: path.clone(),
                home: home.path().into(),
                state: State::Building,
                limits: keystone_config::engine_install::Limits {
                    memory: 64 << 20, swap: 0, cpus: 1, timeout: 5,
                    disk: 16 << 20, processes: 32,
                },
                charged: true, disk_bytes: 0, error: None, process: None,
                owner: Identity::read(std::process::id()).unwrap(),
                spawn_pending: false, scope: None,
                command: None,
            };
            let mut runner = Runner {
                job: &mut job, dir: &dir,
                cancel: Arc::new(AtomicBool::new(false)),
                lease: None,
                deadline: Instant::now() + Duration::from_secs(5),
                scope: None, log: Vec::new(), last_output: Vec::new(),
            };
            for (kind, args) in [
                ("pip", vec!["python", "-I", "-m", "pip", "--isolated", "install", "--no-index", "fixture"]),
                ("git", vec!["git", "-c", "credential.helper=", "--version"]),
                ("venv", vec!["python", "-I", "-m", "venv", "--without-pip", "venv"]),
            ] {
                let argv: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
                runner.run(CommandPhase::Build, &argv, &path, &env).await.unwrap();
                let report: serde_json::Value = serde_json::from_slice(
                    &dir.read(Path::new(&format!("environment-{kind}.json")), 65536).unwrap()
                ).unwrap();
                assert_eq!(report["argv"], serde_json::json!(&args[1..]));
                let actual: BTreeMap<String, String> =
                    serde_json::from_value(report["env"].clone()).unwrap();
                let mut expected = env.clone();
                expected.insert("HOME".into(), path.join("home").to_string_lossy().into_owned());
                expected.insert("LANG".into(), "C.UTF-8".into());
                assert_eq!(actual, expected, "{kind} inherited parent configuration");
            }
        });
    }
}
