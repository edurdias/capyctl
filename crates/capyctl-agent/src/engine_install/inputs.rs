//! ADR 0044 §§2–4: transports stage data, never recipe hooks or credentials.
use super::{Error, Result};
use async_trait::async_trait;
use capyctl_config::engine_install::Invocation;
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

#[async_trait]
pub trait InputProvider: Send + Sync {
    async fn artifact(&self, origin: &str, destination: &Path, limit: u64) -> Result<()>;
    /// An explicit host-owned mirror may supply an immutable Git bundle. The
    /// selected commit is still verified by the ordinary pinned checkout.
    async fn source_bundle(
        &self,
        _origin: &str,
        _commit: &str,
        _destination: &Path,
        _limit: u64,
    ) -> Result<bool> {
        Ok(false)
    }
}
pub struct HttpInputs {
    client: reqwest::Client,
}
impl HttpInputs {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(3600))
            .no_proxy()
            .build()
            .map_err(|e| Error::refuse(format!("download_client: {e}")))?;
        Ok(Self { client })
    }
}
fn output(path: &Path) -> Result<std::fs::File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?)
}
#[async_trait]
impl InputProvider for HttpInputs {
    async fn artifact(&self, origin: &str, destination: &Path, limit: u64) -> Result<()> {
        let mut response = self
            .client
            .get(origin)
            .send()
            .await
            .map_err(|_| Error::refuse("download_failed"))?
            .error_for_status()
            .map_err(|_| Error::refuse("download_failed"))?;
        if response.content_length().is_some_and(|n| n > limit) {
            return Err(Error::refuse("disk_limit"));
        }
        let mut file = output(destination)?;
        let mut total = 0u64;
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|_| Error::refuse("download_failed"))?
        {
            total = total
                .checked_add(bytes.len() as u64)
                .filter(|&n| n <= limit)
                .ok_or_else(|| Error::refuse("disk_limit"))?;
            file.write_all(&bytes)?;
        }
        file.sync_all()?;
        Ok(())
    }
}
/// Explicit offline mirrors are host inputs, not fields in portable recipes.
/// There is no fallback lookup, shared cache mutation or ambient wheel directory.
#[derive(Default)]
pub struct LocalInputs {
    pub artifacts: BTreeMap<String, PathBuf>,
    pub source_bundles: BTreeMap<(String, String), PathBuf>,
}
fn copy(source: &Path, destination: &Path, limit: u64) -> Result<()> {
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(source)?;
    if !source.metadata()?.is_file() || source.metadata()?.len() > limit {
        return Err(Error::refuse("unsafe_or_oversized_mirror_input"));
    }
    let mut reader = source.take(limit.saturating_add(1));
    let mut destination = output(destination)?;
    if std::io::copy(&mut reader, &mut destination)? > limit {
        return Err(Error::refuse("disk_limit"));
    }
    destination.sync_all()?;
    Ok(())
}
#[async_trait]
impl InputProvider for LocalInputs {
    async fn artifact(&self, origin: &str, destination: &Path, limit: u64) -> Result<()> {
        copy(
            self.artifacts
                .get(origin)
                .ok_or_else(|| Error::refuse("offline_artifact_unavailable"))?,
            destination,
            limit,
        )
    }
    async fn source_bundle(
        &self,
        origin: &str,
        commit: &str,
        destination: &Path,
        limit: u64,
    ) -> Result<bool> {
        let path = self
            .source_bundles
            .get(&(origin.into(), commit.into()))
            .ok_or_else(|| Error::refuse("offline_source_unavailable"))?;
        copy(path, destination, limit)?;
        Ok(true)
    }
}

pub async fn sandbox_available() -> bool {
    let mut command = tokio::process::Command::new("/usr/bin/bwrap");
    command
        .args([
            "--unshare-net",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind",
            "/lib",
            "/lib",
            "--ro-bind",
            "/lib64",
            "/lib64",
            "--",
            "/usr/bin/true",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(2), command.status())
        .await
        .is_ok_and(|r| r.is_ok_and(|s| s.success()))
}
pub fn confine(invocation: Invocation, root: &Path) -> Result<Invocation> {
    let mut argv = vec![
        "/usr/bin/bwrap".into(),
        "--unshare-net".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-uts".into(),
        "--die-with-parent".into(),
        "--ro-bind".into(),
        "/usr".into(),
        "/usr".into(),
    ];
    for path in ["/lib", "/lib64", "/bin", "/sbin"] {
        if Path::new(path).exists() {
            argv.extend(["--ro-bind".into(), path.into(), path.into()]);
        }
    }
    argv.extend([
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--ro-bind".into(),
        root.to_string_lossy().into_owned(),
        root.to_string_lossy().into_owned(),
    ]);
    // Strict build code may write only build/output areas, not the journal,
    // receipt marker, patches, locked tools or staged immutable downloads.
    for name in [
        "source", "venv", "build", "prefix", "wheels", "cache", "tmp", "home", "reports",
    ] {
        let path = root.join(name);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            let path = path.to_string_lossy().into_owned();
            argv.extend(["--bind".into(), path.clone(), path]);
        }
    }
    argv.extend([
        "--chdir".into(),
        invocation.cwd.to_string_lossy().into_owned(),
        "--".into(),
    ]);
    argv.extend(invocation.argv);
    Ok(Invocation { argv, ..invocation })
}
