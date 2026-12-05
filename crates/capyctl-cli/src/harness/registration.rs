pub use super::transaction::Changes;
use super::{
    document::Document,
    storage::{conflict, Image},
    Adapter, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Default, Serialize, Deserialize)]
pub struct History {
    backup: Option<String>,
    mode: u32,
    written: String,
    // A refresh must not make someone else's intervening edits look like
    // our own bytes on removal.
    changed_outside_registration: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub registration: String,
    pub dir: PathBuf,
    pub model_file: String,
    pub settings_file: String,
    pub endpoint: String,
    pub store_id: Option<String>,
    pub key_id: Option<String>,
    pub provider: Value,
    pub models: History,
    pub settings: History,
    pub previous: BTreeMap<String, Option<Value>>,
    pub default: Option<String>,
    pub backups: Vec<String>,
}
impl Record {
    pub fn fresh(
        dir: PathBuf,
        model_file: &Path,
        settings_file: &Path,
        endpoint: String,
        store_id: Option<String>,
    ) -> Self {
        Self {
            registration: format!("{:032x}", u128::from(ulid::Ulid::new())),
            dir,
            model_file: model_file.file_name().unwrap().to_str().unwrap().into(),
            settings_file: settings_file.file_name().unwrap().to_str().unwrap().into(),
            endpoint,
            store_id,
            key_id: None,
            provider: Value::Null,
            models: History::default(),
            settings: History::default(),
            previous: BTreeMap::new(),
            default: None,
            backups: Vec::new(),
        }
    }
    pub fn valid(&self) -> bool {
        let store_valid = self
            .store_id
            .as_deref()
            .is_none_or(|id| ulid::Ulid::from_string(id).is_ok());
        store_valid
            && self.registration.len() == 32
            && self.registration.bytes().all(|b| b.is_ascii_hexdigit())
            && self.dir.is_absolute()
            && matches!(
                self.model_file.as_str(),
                "models.json" | "models.yml" | "models.yaml"
            )
            && matches!(
                self.settings_file.as_str(),
                "settings.json" | "config.yml" | "config.yaml"
            )
            && super::discovery::endpoint(&self.endpoint).is_ok()
            && self
                .key_id
                .as_deref()
                .is_none_or(capyctl_store::inference_keys::valid_id)
            && self
                .backups
                .iter()
                .chain(self.models.backup.iter())
                .chain(self.settings.backup.iter())
                .all(|name| {
                    name.strip_prefix("backup-")
                        .is_some_and(|s| ulid::Ulid::from_string(s).is_ok())
                })
            && self.provider.is_object()
    }
    pub fn key_path(&self, state: &Path) -> PathBuf {
        state.join(format!("key-{}", self.registration))
    }
}
pub fn backup(
    file: &Image,
    state: &Path,
    backups: &mut Vec<String>,
    changes: &mut Changes,
) -> Result<Option<String>> {
    let Some(bytes) = &file.bytes else {
        return Ok(None);
    };
    let name = format!("backup-{}", ulid::Ulid::new());
    let image = Image::read(&state.join(&name), true)?;
    if image.bytes.is_some() {
        return Err(conflict(&image.path, "backup"));
    }
    changes.push(image, Some(bytes.clone()), 0o600);
    backups.push(name.clone());
    Ok(Some(name))
}
pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn save(
    doc: Document,
    history: &mut History,
    state: &Path,
    backups: &mut Vec<String>,
    force: bool,
    changes: &mut Changes,
) -> Result<()> {
    let bytes = doc.bytes().to_vec();
    if doc.file.bytes.as_ref() == Some(&bytes) {
        return Ok(());
    }
    if history.written.is_empty() {
        history.mode = doc.file.mode();
        history.backup = backup(&doc.file, state, backups, changes)?;
    } else if force {
        backup(&doc.file, state, backups, changes)?;
    }
    if !history.written.is_empty()
        && !doc
            .file
            .bytes
            .as_deref()
            .is_some_and(|b| digest(b) == history.written)
        && digest(&bytes) != history.written
    {
        history.changed_outside_registration = true;
    }
    history.written = digest(&bytes);
    let mode = doc.file.mode();
    changes.push(doc.file, Some(bytes), mode);
    Ok(())
}
pub fn restore(
    doc: Document,
    history: &History,
    state: &Path,
    changes: &mut Changes,
) -> Result<bool> {
    if !history.changed_outside_registration
        && doc
            .file
            .bytes
            .as_deref()
            .is_some_and(|b| digest(b) == history.written)
    {
        let original = history
            .backup
            .as_ref()
            .map(|name| {
                let b = Image::read(&state.join(name), true)?;
                b.bytes.ok_or_else(|| conflict(&b.path, "backup missing"))
            })
            .transpose()?;
        let mode = if doc.file.bytes.is_some() {
            doc.file.mode()
        } else {
            history.mode
        };
        changes.push(doc.file, original, mode);
        Ok(true)
    } else {
        let bytes = doc.bytes().to_vec();
        if doc.file.bytes.is_some() {
            let mode = doc.file.mode();
            changes.push(doc.file, Some(bytes), mode);
        }
        Ok(false)
    }
}
pub fn provider(adapter: Adapter, r: &Record, state: &Path, models: Vec<Value>) -> Result<Value> {
    let reference = if r.key_id.is_some() {
        let path = r.key_path(state);
        let path = path
            .to_str()
            .ok_or_else(|| super::error("invalid_config", "The harness key path must be UTF-8."))?;
        format!("!cat -- '{}'", path.replace('\'', "'\\''"))
    } else {
        "no-key".into()
    };
    // Both clients otherwise send `store: false`. CapyCTL offers inference,
    // not OpenAI stored completions; this is a transport setting, not a
    // capability inferred from a model name.
    // https://unpkg.com/@earendil-works/pi-coding-agent@0.84.4/docs/models.md
    // https://github.com/can1357/oh-my-pi/blob/v19.4.3/docs/models.md
    let mut p = json!({"baseUrl":r.endpoint,"api":"openai-completions","apiKey":reference,
                       "compat":{"supportsStore":false},"models":models});
    if adapter == Adapter::Pi {
        p["name"] = "CapyCTL".into();
        p["x-capyctl-managed"] = r.registration.clone().into();
    }
    Ok(p)
}
fn models(p: &Value) -> impl Iterator<Item = &Value> {
    p["models"].as_array().into_iter().flatten()
}
pub fn edited(current: Option<&Value>, last: Option<&Value>) -> bool {
    let (Some(cur), Some(old)) = (current, last) else {
        return current.is_some() || last.is_some();
    };
    if !cur.is_object() || !cur["models"].is_array() {
        return true;
    }
    // Earlier registrations did not manage `compat`. Extend them without
    // replacing an explicit user choice, or claiming unrelated switches.
    if cur.get("compat").is_some_and(|v| {
        !v.is_object()
            || v.get("supportsStore")
                .is_some_and(|setting| setting != false)
    }) || old.pointer("/compat/supportsStore").is_some()
        && cur.pointer("/compat/supportsStore").is_none()
    {
        return true;
    }
    if old
        .as_object()
        .into_iter()
        .flatten()
        .any(|(k, v)| !matches!(k.as_str(), "models" | "compat") && cur.get(k) != Some(v))
    {
        return true;
    }
    if models(old).count() != models(cur).count() {
        return true;
    }
    models(old).zip(models(cur)).any(|(a, b)| {
        a.as_object()
            .into_iter()
            .flatten()
            .any(|(k, v)| b.get(k) != Some(v))
    })
}
pub fn merge(current: Option<&Value>, old: &Value, planned: &mut Value) -> Value {
    let mut out = planned.clone();
    if let Some(cur) = current {
        for (k, v) in cur.as_object().into_iter().flatten() {
            if old.is_object() && old.get(k).is_none() && out.get(k).is_none() {
                out[k] = v.clone();
            }
        }
        if old.is_object() {
            for (key, value) in cur["compat"].as_object().into_iter().flatten() {
                if planned["compat"].get(key).is_none() {
                    out["compat"][key] = value.clone();
                }
            }
        }
        let by_id: BTreeMap<_, _> = models(cur)
            .filter_map(|m| Some((m["id"].as_str()?, m)))
            .collect();
        let owned: BTreeMap<_, _> = models(old)
            .filter_map(|m| Some((m["id"].as_str()?, m)))
            .collect();
        for (model, managed) in out["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(planned["models"].as_array_mut().unwrap())
        {
            let id = model["id"].as_str().unwrap();
            if let Some(m) = by_id.get(id) {
                let last = owned.get(id);
                for (k, v) in m.as_object().into_iter().flatten() {
                    if k != "id" && last.is_none_or(|o| o.get(k).is_none()) {
                        // A newly discovered context limit must not claim
                        // a field the user already supplied for this ID.
                        managed.as_object_mut().unwrap().remove(k);
                        model[k] = v.clone();
                    }
                }
            }
        }
    }
    out
}
