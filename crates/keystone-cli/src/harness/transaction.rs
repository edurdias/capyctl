//! Undo log for the few files in one registration change. The intent is synced
//! before staging; no target changes until every preimage exists privately.
//! The manifest contains hashes and paths, never provider contents or keys.
use super::{
    encode,
    registration::digest,
    storage::{conflict, unsafe_file, Image},
    Result,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

struct Change {
    file: Image,
    bytes: Option<Vec<u8>>,
    mode: u32,
}
#[derive(Default)]
pub struct Changes(Vec<Change>);
#[derive(Serialize, Deserialize)]
struct Journal {
    committed: bool,
    entries: Vec<Entry>,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    private: bool,
    before: Option<String>,
    mode: u32,
    after: Option<String>,
    after_mode: u32,
}
fn fingerprint(bytes: Option<&[u8]>) -> Option<String> {
    bytes.map(digest)
}
fn stage(state: &Path, i: usize) -> Result<Image> {
    Image::read(&state.join(format!("undo-{i}")), true)
}
pub fn manifest(state: &Path) -> Result<Image> {
    Image::read(&state.join("transaction.json"), true)
}
impl Changes {
    pub fn push(&mut self, file: Image, bytes: Option<Vec<u8>>, mode: u32) {
        if file.bytes != bytes || bytes.is_some() && file.mode() != mode {
            self.0.push(Change { file, bytes, mode });
        }
    }
    pub fn apply(self, state: &Path) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        for c in &self.0 {
            c.file.check()?;
        }
        let marker = manifest(state)?;
        if marker.bytes.is_some() {
            return Err(conflict(
                &marker.path,
                "unfinished transaction; rerun first",
            ));
        }
        let mut journal = Journal {
            committed: false,
            entries: self
                .0
                .iter()
                .map(|c| Entry {
                    path: c.file.path.clone(),
                    private: c.file.private(),
                    before: fingerprint(c.file.bytes.as_deref()),
                    mode: c.file.mode(),
                    after: fingerprint(c.bytes.as_deref()),
                    after_mode: c.mode,
                })
                .collect(),
        };
        marker.replace(Some(&encode(&journal)?), 0o600)?;
        let result = (|| {
            for (i, c) in self.0.iter().enumerate() {
                if let Some(bytes) = &c.file.bytes {
                    let temp = stage(state, i)?;
                    if temp.bytes.is_some() {
                        return Err(conflict(&temp.path, "undo slot"));
                    }
                    temp.replace(Some(bytes), 0o600)?;
                }
            }
            for c in self.0 {
                c.file.replace(c.bytes.as_deref(), c.mode)?;
            }
            journal.committed = true;
            manifest(state)?.replace(Some(&encode(&journal)?), 0o600)
        })();
        recover(state)?;
        result
    }
}
/// Must hold the registration lock. Old/new hashes avoid undoing an edit by
/// another program, including one made after the process died.
pub fn recover(state: &Path) -> Result<()> {
    let marker = manifest(state)?;
    let Some(bytes) = &marker.bytes else {
        return Ok(());
    };
    let journal: Journal = serde_json::from_slice(bytes).map_err(|_| unsafe_file(&marker.path))?;
    for (i, e) in journal.entries.iter().enumerate().rev() {
        let name = e.path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let allowed = if e.private {
            e.path.parent() == Some(state)
                && (matches!(name, "registration.json" | "pending.json")
                    || name
                        .strip_prefix("backup-")
                        .is_some_and(|s| ulid::Ulid::from_string(s).is_ok()))
        } else {
            matches!(
                name,
                "models.json"
                    | "settings.json"
                    | "models.yaml"
                    | "models.yml"
                    | "config.yml"
                    | "config.yaml"
                    | "opencode.json"
            )
        };
        if !allowed || e.mode & !0o7777 != 0 || e.private && e.mode != 0o600 {
            return Err(unsafe_file(&marker.path));
        }
        let temp = stage(state, i)?;
        if !journal.committed {
            let current = Image::read(&e.path, e.private)?;
            let hash = fingerprint(current.bytes.as_deref());
            if hash == e.after
                && (hash.is_none() || current.mode() == e.after_mode)
                && (hash != e.before || current.mode() != e.mode)
            {
                if fingerprint(temp.bytes.as_deref()) != e.before {
                    return Err(conflict(&temp.path, "missing rollback copy"));
                }
                current.replace(temp.bytes.as_deref(), e.mode)?;
            }
            // A different value belongs to another program, not this write.
        }
        if temp.bytes.is_some() {
            temp.replace(None, 0o600)?;
        }
    }
    marker.replace(None, 0o600)
}
