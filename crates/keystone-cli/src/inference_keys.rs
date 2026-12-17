//! SPEC §§10, 13.3 / ADR 0050: a new secret is delivered exactly here,
//! directly to a terminal or a privately held descriptor. No request journal.
use crate::{
    client::RoleClient,
    detail::Detail,
    grammar::KeyAction,
    output::{json_result, OutputFormat, StructuredError},
};
use keystone_store::inference_keys::{valid_id, valid_name};
use nix::{
    fcntl::{openat, AtFlags, OFlag},
    sys::stat::{fstatat, Mode},
    unistd::{geteuid, unlinkat, UnlinkatFlags},
};
use reqwest::Method;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Component, Path},
};

pub(crate) const ROOT: &str = "/inference/keys";
fn delivery() -> StructuredError {
    StructuredError {
        code: "inference_key_delivery",
        retry_after_ms: None,
        message: "Use a terminal or --key-file with a new file in an owner-only (0700) directory, without symlinks.".into(),
    }
}
fn check_selector(selector: &str) -> Result<(), StructuredError> {
    if valid_name(selector) || valid_id(selector) {
        Ok(())
    } else {
        Err(StructuredError {
            code: "inference_key_name_invalid",
            retry_after_ms: None,
            message: "Expected a key name or stable ik_ ID".into(),
        })
    }
}
pub(crate) struct Destination {
    parent: File,
    name: std::ffi::OsString,
    file: File,
    keep: bool,
}
impl Destination {
    pub(crate) fn create(path: &Path) -> Result<Self, StructuredError> {
        let directory = |parent: Option<i32>, name: &Path| {
            opened(parent, name, OFlag::O_DIRECTORY | OFlag::O_RDONLY)
        };
        let mut parent = directory(None, Path::new("."))?;
        for component in path.parent().ok_or_else(delivery)?.components() {
            if component != Component::CurDir {
                parent = directory(Some(parent.as_raw_fd()), Path::new(component.as_os_str()))?;
            }
        }
        let name = path.file_name().ok_or_else(delivery)?.to_owned();
        if !private_parent(&parent)? {
            return Err(delivery());
        }
        let file = opened(
            Some(parent.as_raw_fd()),
            Path::new(&name),
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY,
        )?;
        let dest = Self {
            parent,
            name,
            file,
            keep: false,
        };
        dest.file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| delivery())?;
        dest.check()?;
        Ok(dest)
    }
    fn same_entry(&self) -> bool {
        let Ok(stat) = fstatat(
            Some(self.parent.as_raw_fd()),
            Path::new(&self.name),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) else {
            return false;
        };
        self.file
            .metadata()
            .is_ok_and(|meta| meta.dev() == stat.st_dev && meta.ino() == stat.st_ino)
    }
    fn check(&self) -> Result<(), StructuredError> {
        let m = self.file.metadata().map_err(|_| delivery())?;
        if private_parent(&self.parent)?
            && self.same_entry()
            && m.is_file()
            && m.nlink() == 1
            && m.uid() == geteuid().as_raw()
            && m.mode() & 0o7777 == 0o600
        {
            Ok(())
        } else {
            Err(delivery())
        }
    }
    pub(crate) fn write(&mut self, secret: &str) -> Result<(), StructuredError> {
        self.check()?;
        writeln!(self.file, "{secret}")
            .and_then(|_| self.file.sync_all())
            .and_then(|_| self.parent.sync_all())
            .map_err(|_| delivery())?;
        self.check()
    }
    pub(crate) fn persist(mut self) {
        self.keep = true;
    }
}
fn private_parent(dir: &File) -> Result<bool, StructuredError> {
    let m = dir.metadata().map_err(|_| delivery())?;
    Ok(m.is_dir() && m.uid() == geteuid().as_raw() && m.mode() & 0o7777 == 0o700)
}
fn opened(parent: Option<i32>, name: &Path, flags: OFlag) -> Result<File, StructuredError> {
    let fd = openat(
        parent,
        name,
        flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| delivery())?;
    // openat just handed ownership of this new descriptor to us.
    Ok(unsafe { File::from_raw_fd(fd) })
}
impl Drop for Destination {
    fn drop(&mut self) {
        if !self.keep && self.same_entry() {
            let _ = unlinkat(
                Some(self.parent.as_raw_fd()),
                Path::new(&self.name),
                UnlinkatFlags::NoRemoveDir,
            );
        }
    }
}

pub async fn execute(
    action: &KeyAction,
    state: &Path,
    config: Option<&Path>,
    format: OutputFormat,
    terminal: bool,
    stdout: &mut impl Write,
) -> Result<(), StructuredError> {
    let mut destination = match action {
        KeyAction::Create {
            key_file: Some(path),
            ..
        } => Some(Destination::create(path)?),
        KeyAction::Create { key_file: None, .. } if !terminal => return Err(delivery()),
        _ => None,
    };
    let api = RoleClient::new(state, config)?;
    let mut value = match action {
        KeyAction::List => api.request(Method::GET, ROOT, None).await?,
        KeyAction::Create { name, .. } => {
            api.request(Method::POST, ROOT, Some(json!({"name":name})))
                .await?
        }
        KeyAction::Revoke { selector } => {
            check_selector(selector)?;
            revoke(&api, selector).await?
        }
    };
    let delivered = (|| {
        if let Some(file) = destination.as_mut() {
            let secret = value
                .as_object_mut()
                .and_then(|obj| obj.remove("secret"))
                .ok_or_else(delivery)?;
            file.write(secret.as_str().ok_or_else(delivery)?)?;
        }
        match format {
            OutputFormat::Json => writeln!(stdout, "{}", json_result(&value, terminal)),
            OutputFormat::Text => write!(stdout, "{}", render(action, &value)),
        }
        .and_then(|_| stdout.flush())
        .map_err(|_| match action {
            KeyAction::Create { .. } => delivery(),
            _ => StructuredError {
                code: "internal",
                retry_after_ms: None,
                message: "Could not write command output.".into(),
            },
        })
    })();
    if delivered.is_err() && matches!(action, KeyAction::Create { .. }) {
        if let Some(id) = value["key"]["id"].as_str().filter(|id| valid_id(id)) {
            if revoke(&api, id).await.is_err() {
                return Err(StructuredError {
                    code: "inference_key_delivery",
                    retry_after_ms: None,
                    message: format!("Delivery failed and revocation was not confirmed. Check inference keys list and revoke {id}."),
                });
            }
        }
    } else if let Some(file) = destination.as_mut() {
        file.keep = true;
    }
    delivered
}
pub(crate) async fn revoke(api: &RoleClient, selector: &str) -> Result<Value, StructuredError> {
    api.request(
        Method::POST,
        &format!("{ROOT}/{selector}/revoke"),
        Some(json!({})),
    )
    .await
}
pub fn render(action: &KeyAction, value: &Value) -> String {
    let created = |key: &Value| {
        key["created_at_ms"]
            .as_i64()
            .and_then(|ms| time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok())
            .map_or_else(
                || "Unknown".into(),
                |t| {
                    format!(
                        "{} {:02}:{:02}:{:02} UTC",
                        t.date(),
                        t.hour(),
                        t.minute(),
                        t.second()
                    )
                },
            )
    };
    let fields = |key: &Value| {
        vec![
            key["name"].as_str().unwrap_or_default().into(),
            key["id"].as_str().unwrap_or_default().into(),
            created(key),
        ]
    };
    match action {
        KeyAction::List => crate::table::table(
            &["NAME", "ID", "CREATED"],
            &value["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .map(fields)
                .collect::<Vec<_>>(),
        ),
        _ => {
            let key = &value["key"];
            let mut detail = Detail::new(if matches!(action, KeyAction::Create { .. }) {
                "Inference key created"
            } else {
                "Inference key revoked"
            })
            .row("Name", key["name"].as_str().unwrap_or_default())
            .row("ID", key["id"].as_str().unwrap_or_default())
            .row("Created", created(key));
            if let Some(secret) = value["secret"].as_str() {
                detail = detail.row("Key (shown once)", secret);
            }
            detail.render()
        }
    }
}
