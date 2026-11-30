//! ADR 0044 §4: only owned process groups are stopped; uncertainty retains charges.
use super::{Error, Job, Result, State};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Stdio,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Identity {
    pub pid: u32,
    pub start_ticks: u64,
    pub boot: String,
}
impl Identity {
    pub fn read(pid: u32) -> Result<Self> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let fields: Vec<_> = text
            .rsplit_once(") ")
            .ok_or_else(|| Error::refuse("process_identity_unavailable"))?
            .1
            .split_whitespace()
            .collect();
        Ok(Self {
            pid,
            start_ticks: fields
                .get(19)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| Error::refuse("process_identity_unavailable"))?,
            boot: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                .trim()
                .into(),
        })
    }
    pub fn matches(&self) -> bool {
        Self::read(self.pid).is_ok_and(|i| i.start_ticks == self.start_ticks && i.boot == self.boot)
    }
}

pub fn group_present(pid: u32) -> Result<bool> {
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let stat = match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if let Some((_, tail)) = stat.rsplit_once(") ") {
            let fields: Vec<_> = tail.split_whitespace().collect();
            if fields.get(2).and_then(|n| n.parse::<u32>().ok()) == Some(pid)
                && fields.first() != Some(&"Z")
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub struct Runner<'a> {
    pub job: &'a mut Job,
    pub dir: &'a super::safe_fs::Directory,
    pub cancel: Arc<AtomicBool>,
    pub deadline: Instant,
    pub scope: Option<PathBuf>,
    pub log: Vec<u8>,
    pub last_output: Vec<u8>,
}
impl Runner<'_> {
    pub async fn run(
        &mut self,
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
            .stderr(Stdio::piped())
            .kill_on_drop(true);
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
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.job.spawn_pending = false;
                super::persist(self.dir, self.job)?;
                return Err(error.into());
            }
        };
        let pid = child
            .id()
            .ok_or_else(|| Error::refuse("process_identity_unavailable"))?;
        let mut owned = OwnedGroup(Some(pid));
        let identity = match Identity::read(pid) {
            Ok(i) => i,
            Err(error) => {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
                if child.wait().await.is_ok() {
                    owned.0 = None;
                    self.job.spawn_pending = false;
                    super::persist(self.dir, self.job)?;
                }
                return Err(error);
            }
        };
        self.job.process = Some(identity);
        self.job.spawn_pending = false;
        super::persist(self.dir, self.job)?;
        let out = tokio::spawn(capture(
            child.stdout.take().expect("piped stdout"),
            self.job.home.clone(),
        ));
        let err = tokio::spawn(capture(
            child.stderr.take().expect("piped stderr"),
            self.job.home.clone(),
        ));
        let mut failure = None;
        let mut next_disk_check = Instant::now();
        // Observe exit without reaping, so the PID cannot be reused before
        // terminating helpers in the owned group.
        loop {
            let exited = observe_exit(pid)?;
            if exited {
                break;
            }
            if self.cancel.load(Ordering::Acquire)
                || self.dir.open_file(Path::new("cancel.request")).is_ok()
            {
                failure = Some("cancelled");
            } else if Instant::now() >= self.deadline {
                failure = Some("timeout");
            } else if Instant::now() >= next_disk_check {
                next_disk_check = Instant::now() + Duration::from_millis(250);
                if self.dir.disk_bytes()? > self.job.limits.disk {
                    failure = Some("disk_limit");
                }
            }
            if failure.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // A build may fork helpers which outlive its leader. They remain owned.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
        if let Some(scope) = &self.scope {
            std::fs::write(scope.join("cgroup.kill"), "1")?;
        }
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .map_err(|_| Error::refuse("outcome_unknown"))??;
        owned.0 = None;
        for task in [out, err] {
            match tokio::time::timeout(Duration::from_secs(2), task).await {
                Ok(Ok(bytes)) => {
                    let remaining = 65536usize.saturating_sub(self.log.len());
                    self.log
                        .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
                    let remaining = 65536usize.saturating_sub(self.last_output.len());
                    self.last_output
                        .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
                }
                _ => {
                    failure = Some("outcome_unknown");
                }
            }
        }
        if group_present(pid)? {
            failure = Some("outcome_unknown");
        }
        if let Some(scope) = &self.job.scope {
            if scope.populated(&self.job.operation_id).unwrap_or(true) {
                failure = Some("outcome_unknown");
            }
        }
        if failure != Some("outcome_unknown") {
            self.job.process = None;
        }
        self.job.spawn_pending = false;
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

async fn capture(mut pipe: impl AsyncRead + Unpin, home: PathBuf) -> Vec<u8> {
    let mut output = Vec::new();
    let mut line = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                redact(&line, &home, &mut output);
                line.clear();
            } else if line.len() < 8192 {
                line.push(byte);
            }
        }
    }
    if !line.is_empty() {
        redact(&line, &home, &mut output);
    }
    output
}
fn redact(line: &[u8], home: &Path, output: &mut Vec<u8>) {
    if output.len() >= 65536 {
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
        text.replace(home.to_string_lossy().as_ref(), "/home/me")
    };
    let remaining = 65535usize.saturating_sub(output.len());
    output.extend_from_slice(&text.as_bytes()[..text.len().min(remaining)]);
    output.push(b'\n');
}

pub fn terminal(state: State) -> bool {
    matches!(state, State::Installed | State::Failed | State::Cancelled)
}

fn observe_exit(pid: u32) -> Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let observed = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if observed != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { info.si_pid() } != 0)
}
