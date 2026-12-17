//! The build this binary is: its version and, for a release build, the commit
//! it was built from.
//!
//! `packaging/release.sh` sets `KEYSTONE_BUILD_COMMIT` for the compile to the
//! commit the tarball's BUILDINFO records, with `-dirty` appended when the
//! tree had uncommitted changes (`KEYSTONE_RELEASE_ALLOW_DIRTY=1`). A plain
//! `cargo build` records none. The value is fixed for a given commit, so a
//! rebuild of it stays byte-identical.
//!
//! `keystone --version` stays exactly `keystone <version>`: the installer and
//! the packaging check compare that whole output, and an installer from an
//! earlier release does the same against a newer binary. `keystone version`
//! prints the same line first and the commit after it (`views`).

use serde_json::{json, Value};

/// The result of `keystone version`: `commit` is null when the build recorded
/// none, and `prerelease` is true when the version carries a SemVer prerelease
/// suffix (such as `-dev` or `-rc.N`), distinguishing development and candidate
/// builds from published releases (#383).
pub fn json() -> Value {
    let version = env!("CARGO_PKG_VERSION");
    let commit = option_env!("KEYSTONE_BUILD_COMMIT").filter(|commit| !commit.is_empty());
    let prerelease = version.contains('-');
    json!({
        "name": "keystone",
        "version": version,
        "commit": commit,
        "prerelease": prerelease,
    })
}
