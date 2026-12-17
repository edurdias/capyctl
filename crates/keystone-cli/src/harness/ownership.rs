//! A non-secret receipt survives both a lost create response and a damaged
//! provider record. Recovery never revokes a key merely because its name fits.
use super::{
    encode, error, pending, revoke_confirmed,
    storage::{unsafe_file, Image},
    Adapter, Result, Role,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
#[derive(Serialize, Deserialize)]
pub struct Owner {
    pub registration: String,
    pub store_id: Option<String>,
    pub key_id: Option<String>,
    /// For manual cleanup if registration.json can no longer be decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_file: Option<PathBuf>,
}
impl Owner {
    pub fn file(state: &Path) -> Result<Image> {
        Image::read(&state.join("owner.json"), true)
    }
    pub fn read(image: &Image) -> Result<Option<Self>> {
        let Some(bytes) = &image.bytes else {
            return Ok(None);
        };
        let o: Self = serde_json::from_slice(bytes).map_err(|_| unsafe_file(&image.path))?;
        if o.registration.len() != 32
            || !o.registration.bytes().all(|c| c.is_ascii_hexdigit())
            || o.store_id
                .as_ref()
                .is_some_and(|s| ulid::Ulid::from_string(s).is_err())
            || o.key_id
                .as_deref()
                .is_some_and(|id| !keystone_store::inference_keys::valid_id(id))
        {
            return Err(unsafe_file(&image.path));
        }
        Ok(Some(o))
    }
    pub fn name(&self, adapter: Adapter) -> String {
        format!("{}-{}", adapter.name(), &self.registration[26..])
    }
    pub fn write(&self, image: &Image) -> Result<()> {
        image.replace(Some(&encode(self)?), 0o600)
    }
    pub fn discard_key(&self, state: &Path) -> Result<()> {
        // The containing directory is strictly 0700. The leaf must still be
        // an owned single-link regular file; refusing to *use* a wrong-mode
        // key must not prevent removal. Do not copy it into an undo journal.
        let key = Image::read_for_unlink(&state.join(format!("key-{}", self.registration)))?;
        key.replace(None, 0o600)
    }
    pub fn discard(&self, state: &Path) -> Result<()> {
        self.discard_key(state)?;
        Self::file(state)?.replace(None, 0o600)
    }
    pub async fn revoke(&self, role: Option<&Role>, adapter: Adapter) -> Result<()> {
        let role = role.filter(|r| Some(&r.store_id) == self.store_id.as_ref());
        if let Some(id) = &self.key_id {
            if let Some(r) = role {
                if revoke_confirmed(&r.api, id).await {
                    return Ok(());
                }
            }
            return Err(pending(id));
        }
        let name = self.name(adapter);
        let candidate = role
            .and_then(|r| r.keys.iter().find(|k| k["name"] == name))
            .and_then(|k| k["id"].as_str())
            .filter(|s| keystone_store::inference_keys::valid_id(s));
        let detail = candidate
            .map(|id| format!(" (current candidate {id})"))
            .unwrap_or_default();
        Err(error("harness_revocation_pending",format!("Key creation for {name} was interrupted before its ID was recorded{detail}. Check the original role, revoke the verified ID, then use --remove --revocation-confirmed.")))
    }
}
