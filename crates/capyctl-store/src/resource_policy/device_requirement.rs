//! Whether a stored resource policy requires a GPU, read without changing
//! anything.
//!
//! Issue 384: a start that cannot read the machine's GPUs has to know whether
//! the state it is about to use already declares device memory domains, and it
//! has to know before it writes anything (opening a store applies pending
//! migrations). [`stored_device_requirement_at`] answers from the database
//! file alone through a read-only, immutable SQLite open: it takes no lock,
//! creates no file and applies no migration. The caller holds the controller
//! lock, so nothing else writes meanwhile.
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

/// What the stored policies say about device memory domains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredDeviceRequirement {
    /// Nothing is stored, or no stored policy has a device domain (a unified
    /// or system-only shape): no GPU is required to serve the state.
    None,
    /// A stored policy has a device memory domain: the state's accounting
    /// names a card.
    Device,
    /// The file cannot be read without recovering it (a write-ahead log or a
    /// rollback journal is waiting to be replayed) or is not in a shape this
    /// probe understands; the caller asks again through the opened store.
    Unknown,
}

/// The requirement a policy document states: `Device` when any domain's
/// memory is `device`.
fn requirement_of(policy_json: &str) -> StoredDeviceRequirement {
    let Ok(policy) = serde_json::from_str::<serde_json::Value>(policy_json) else {
        return StoredDeviceRequirement::Unknown;
    };
    let Some(domains) = policy["controls"]["domains"].as_object() else {
        return StoredDeviceRequirement::Unknown;
    };
    if domains
        .values()
        .any(|domain| domain["memory"].as_str() == Some("device"))
    {
        StoredDeviceRequirement::Device
    } else {
        StoredDeviceRequirement::None
    }
}

fn fold(documents: impl IntoIterator<Item = String>) -> StoredDeviceRequirement {
    let mut found = StoredDeviceRequirement::None;
    for document in documents {
        match requirement_of(&document) {
            StoredDeviceRequirement::Device => return StoredDeviceRequirement::Device,
            StoredDeviceRequirement::Unknown => found = StoredDeviceRequirement::Unknown,
            StoredDeviceRequirement::None => {}
        }
    }
    found
}

fn documents(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT policy_json FROM host_resource_policies")?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// `true` when `error` says the policy table does not exist: a store from
/// before resource policies, which requires nothing.
fn no_such_table(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(_, Some(message)) if message.starts_with("no such table"))
}

/// A percent-encoded `file:` URI for `path`, so that no character of a path
/// can be read as a URI delimiter.
fn immutable_uri(path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' | b'~' => {
                uri.push(char::from(*byte));
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri.push_str("?immutable=1");
    Some(uri)
}

/// The device requirement of the policies stored in the database at `path`,
/// without writing: no file is created, locked or migrated. An absent or empty
/// database requires nothing. A write-ahead log or journal with content means
/// the file needs recovery before it can be read faithfully, so the answer is
/// [`StoredDeviceRequirement::Unknown`].
pub fn stored_device_requirement_at(path: &Path) -> StoredDeviceRequirement {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return StoredDeviceRequirement::None
        }
        Err(_) => return StoredDeviceRequirement::Unknown,
    };
    if !metadata.is_file() {
        return StoredDeviceRequirement::Unknown;
    }
    if metadata.len() == 0 {
        return StoredDeviceRequirement::None;
    }
    for suffix in ["-wal", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(Path::new(&sidecar)) {
            Ok(sidecar) if sidecar.len() > 0 => return StoredDeviceRequirement::Unknown,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return StoredDeviceRequirement::Unknown,
        }
    }
    let Some(uri) = immutable_uri(path) else {
        return StoredDeviceRequirement::Unknown;
    };
    let Ok(conn) = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    ) else {
        return StoredDeviceRequirement::Unknown;
    };
    match documents(&conn) {
        Ok(documents) => fold(documents),
        Err(error) if no_such_table(&error) => StoredDeviceRequirement::None,
        Err(_) => StoredDeviceRequirement::Unknown,
    }
}

impl crate::Store {
    /// The same answer through an opened store, which has applied its
    /// migrations and recovered its log.
    pub fn stored_device_requirement(&self) -> StoredDeviceRequirement {
        match documents(&self.conn) {
            Ok(documents) => fold(documents),
            Err(_) => StoredDeviceRequirement::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(domains: &[(&str, &str)]) -> String {
        let domains: serde_json::Map<String, serde_json::Value> = domains
            .iter()
            .map(|(name, memory)| ((*name).into(), serde_json::json!({ "memory": memory })))
            .collect();
        serde_json::json!({ "controls": { "domains": domains } }).to_string()
    }

    #[test]
    fn only_a_device_domain_is_a_requirement() {
        assert_eq!(
            requirement_of(&policy(&[("gpu0", "device"), ("system", "distinct")])),
            StoredDeviceRequirement::Device
        );
        assert_eq!(
            requirement_of(&policy(&[("unified", "unified")])),
            StoredDeviceRequirement::None
        );
        assert_eq!(requirement_of("{}"), StoredDeviceRequirement::Unknown);
        assert_eq!(requirement_of("rubbish"), StoredDeviceRequirement::Unknown);
    }
}
