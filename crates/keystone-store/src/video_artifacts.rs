//! ADR 0053 §6 / SPEC §13.3: private, bounded disk staging for completed video
//! artifacts (`0700` directory, `0600` files, atomic publish, orphan cleanup).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

/// Owns `<state_dir>/video_artifacts` with private permissions and bounded writes.
#[derive(Debug, Clone)]
pub struct VideoArtifactStore {
    root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedArtifact {
    pub rel_path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error("video artifact exceeds max_artifact_bytes limit of {limit} bytes")]
    TooLarge { limit: u64 },
    #[error("invalid video artifact name `{0}`")]
    InvalidName(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Incremental writer enforcing `max_artifact_bytes` and hashing into a private
/// `.tmp` file before atomic rename.
pub struct ArtifactWriter {
    root: PathBuf,
    temp_path: PathBuf,
    final_name: String,
    file: Option<File>,
    hasher: Sha256,
    written: u64,
    max_bytes: u64,
}

impl VideoArtifactStore {
    /// Open or create the private `0700` artifact directory and remove any
    /// leftover `.tmp` files from an interrupted run.
    pub fn open(root: PathBuf) -> io::Result<Self> {
        if root.exists() {
            if fs::symlink_metadata(&root)?.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "video_artifacts directory must not be a symlink",
                ));
            }
        } else {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&root)?;
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let store = Self { root };
        store.sweep_orphan_temps();
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Remove any `.tmp` files left behind by a crash or cancelled transfer.
    pub fn sweep_orphan_temps(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("tmp") {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// Begin streaming a new artifact for `job_id` into an exclusive `0600`
    /// temporary file, refusing paths outside the store directory.
    pub fn begin_write(
        &self,
        job_id: &str,
        max_bytes: u64,
    ) -> Result<ArtifactWriter, ArtifactError> {
        validate_safe_name(job_id)?;
        let final_name = format!("{job_id}.mp4");
        let temp_name = format!("{job_id}.{}.tmp", ulid::Ulid::new());
        let temp_path = self.root.join(temp_name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)?;
        Ok(ArtifactWriter {
            root: self.root.clone(),
            temp_path,
            final_name,
            file: Some(file),
            hasher: Sha256::new(),
            written: 0,
            max_bytes,
        })
    }

    /// Resolve a stored relative artifact name safely inside `self.root`.
    pub fn resolve_path(&self, rel_name: &str) -> Result<PathBuf, ArtifactError> {
        validate_safe_rel_file(rel_name)?;
        Ok(self.root.join(rel_name))
    }

    /// Best-effort unlink of a stored relative artifact file.
    pub fn remove_rel(&self, rel_name: &str) {
        if let Ok(path) = self.resolve_path(rel_name) {
            let _ = fs::remove_file(path);
        }
    }
}

impl ArtifactWriter {
    pub fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), ArtifactError> {
        let next = self
            .written
            .checked_add(chunk.len() as u64)
            .ok_or(ArtifactError::TooLarge {
                limit: self.max_bytes,
            })?;
        if next > self.max_bytes {
            self.abort();
            return Err(ArtifactError::TooLarge {
                limit: self.max_bytes,
            });
        }
        let file = self.file.as_mut().ok_or_else(|| {
            ArtifactError::Io(io::Error::other("artifact writer already finalized"))
        })?;
        file.write_all(chunk)?;
        self.hasher.update(chunk);
        self.written = next;
        Ok(())
    }

    /// Flush, fsync, and atomically rename the temporary file to `<job_id>.mp4`.
    pub fn finish(mut self) -> Result<StagedArtifact, ArtifactError> {
        let mut file = self.file.take().ok_or_else(|| {
            ArtifactError::Io(io::Error::other("artifact writer already finalized"))
        })?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        let final_path = self.root.join(&self.final_name);
        fs::rename(&self.temp_path, &final_path)?;
        let sha256 = hex::encode(self.hasher.clone().finalize());
        Ok(StagedArtifact {
            rel_path: self.final_name.clone(),
            bytes: self.written,
            sha256,
        })
    }

    pub fn abort(&mut self) {
        let _ = self.file.take();
        let _ = fs::remove_file(&self.temp_path);
    }
}

impl Drop for ArtifactWriter {
    fn drop(&mut self) {
        if self.file.is_some() {
            self.abort();
        }
    }
}

fn validate_safe_name(id: &str) -> Result<(), ArtifactError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ArtifactError::InvalidName(id.into()));
    }
    Ok(())
}

fn validate_safe_rel_file(rel: &str) -> Result<(), ArtifactError> {
    let path = Path::new(rel);
    let mut comps = path.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) if !rel.is_empty() => Ok(()),
        _ => Err(ArtifactError::InvalidName(rel.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    #[test]
    fn private_permissions_sha256_and_byte_limit_are_enforced() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("video_artifacts");
        let store = VideoArtifactStore::open(root.clone()).unwrap();
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);

        let mut writer = store.begin_write("vid_abc123", 10).unwrap();
        writer.write_chunk(b"hello").unwrap();
        let staged = writer.finish().unwrap();
        assert_eq!(staged.rel_path, "vid_abc123.mp4");
        assert_eq!(staged.bytes, 5);
        assert_eq!(
            staged.sha256,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let full = store.resolve_path(&staged.rel_path).unwrap();
        assert_eq!(fs::metadata(&full).unwrap().mode() & 0o777, 0o600);

        // Exceeding max_bytes aborts and removes the temp file cleanly.
        let mut over = store.begin_write("vid_over", 4).unwrap();
        assert!(matches!(
            over.write_chunk(b"12345"),
            Err(ArtifactError::TooLarge { limit: 4 })
        ));
        assert!(store.resolve_path("../escape.mp4").is_err());
    }
}
