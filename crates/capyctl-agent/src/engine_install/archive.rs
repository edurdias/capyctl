//! ADR 0044 / SPEC §15.3: bounded POSIX tar extraction, no links or special files.
use super::{safe_fs::Directory, Error, Result};
use std::{io::Read, os::unix::fs::PermissionsExt, path::Path};
fn octal(bytes: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::refuse("unsafe_archive"))?
        .trim_matches(['\0', ' ']);
    if text.is_empty() {
        Ok(0)
    } else {
        u64::from_str_radix(text, 8).map_err(|_| Error::refuse("unsafe_archive"))
    }
}
fn text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes.split(|&b| b == 0).next().unwrap_or_default())
        .map_err(|_| Error::refuse("unsafe_archive"))
}
pub(super) fn extract(
    dir: &Directory,
    input: &Path,
    output: &Path,
    limit: u64,
    check: &dyn Fn() -> std::io::Result<()>,
) -> Result<()> {
    check()?;
    let mut archive = dir.open_file(input)?;
    dir.create_dir(output)?;
    let mut bytes = 0u64;
    let mut entries = 0usize;
    loop {
        check()?;
        let mut header = [0u8; 512];
        archive.read_exact(&mut header)?;
        if header.iter().all(|&b| b == 0) {
            break;
        }
        entries += 1;
        if entries > 100_000 {
            return Err(Error::refuse("archive_entry_limit"));
        }
        let checksum = octal(&header[148..156])?;
        let actual: u64 = header
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(b)
                }
            })
            .sum();
        if actual != checksum {
            return Err(Error::refuse("archive_checksum_mismatch"));
        }
        let name = text(&header[..100])?;
        let prefix = text(&header[345..500])?;
        let name = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let mut name = name.trim_end_matches('/');
        while let Some(rest) = name.strip_prefix("./") {
            name = rest;
        }
        if name == "." || name.is_empty() {
            if header[156] == b'5' && octal(&header[124..136])? == 0 {
                continue;
            }
            return Err(Error::refuse("unsafe_archive"));
        }
        capyctl_config::engine_install::relative_path(name)?;
        if Path::new(name).components().count() > 64 {
            return Err(Error::refuse("archive_depth_limit"));
        }
        let path = output.join(name);
        let length = octal(&header[124..136])?;
        bytes = bytes
            .checked_add(length)
            .filter(|&n| n <= limit)
            .ok_or_else(|| Error::refuse("disk_limit"))?;
        match header[156] {
            0 | b'0' => {
                if let Some(parent) = path.parent() {
                    dir.create_dir(parent)?;
                }
                if dir.open_file(&path).is_ok() {
                    return Err(Error::refuse("duplicate_archive_path"));
                }
                let copied = dir.write_stream_controlled(
                    &path,
                    Read::by_ref(&mut archive).take(length),
                    length,
                    check,
                )?;
                if copied != length {
                    return Err(Error::refuse("truncated_archive"));
                }
                let permissions = if octal(&header[100..108])? & 0o111 != 0 {
                    0o700
                } else {
                    0o600
                };
                dir.open_file(&path)?
                    .set_permissions(std::fs::Permissions::from_mode(permissions))?;
            }
            b'5' if length == 0 => dir.create_dir(&path)?,
            _ => return Err(Error::refuse("unsafe_archive")),
        }
        let padding = (512 - length % 512) % 512;
        let mut skip = [0u8; 512];
        archive.read_exact(&mut skip[..padding as usize])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tar(name: &str, kind: u8) -> Vec<u8> {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000700\0");
        header[124..136].copy_from_slice(b"00000000003\0");
        header[148..156].fill(b' ');
        header[156] = kind;
        let checksum: u64 = header.iter().map(|&b| u64::from(b)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        let mut bytes = header.to_vec();
        bytes.extend_from_slice(b"ok\n");
        bytes.resize(2048, 0);
        bytes
    }
    #[test] // T57
    fn bounded_native_archive_extracts_regular_files_and_rejects_links_and_escape() {
        let home = tempfile::tempdir().unwrap();
        let dir = Directory::create(&home.path().join("receipt")).unwrap();
        dir.write(Path::new("input.tar"), &tar("bin/tiny", b'0'))
            .unwrap();
        extract(
            &dir,
            Path::new("input.tar"),
            Path::new("prefix"),
            16,
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(dir.read(Path::new("prefix/bin/tiny"), 16).unwrap(), b"ok\n");
        assert_eq!(
            dir.open_file(Path::new("prefix/bin/tiny"))
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for (number, name, kind) in [
            (0, "../escape", b'0'),
            (1, "link", b'2'),
            (2, "hardlink", b'1'),
        ] {
            dir.write(Path::new("hostile.tar"), &tar(name, kind))
                .unwrap();
            assert!(extract(
                &dir,
                Path::new("hostile.tar"),
                Path::new(&format!("rejected-{number}")),
                16,
                &|| Ok(()),
            )
            .is_err());
        }
        assert!(!home.path().join("escape").exists());
        dir.write(Path::new("dot.tar"), &tar("./bin/other", b'0'))
            .unwrap();
        extract(
            &dir,
            Path::new("dot.tar"),
            Path::new("dot-prefix"),
            16,
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(
            dir.read(Path::new("dot-prefix/bin/other"), 16).unwrap(),
            b"ok\n"
        );
    }

    #[test] // T57 / ADR 0044 §4: interruption inside streaming never publishes a partial file.
    fn archive_streaming_observes_cancel_and_deadline_before_publication() {
        for reason in ["cancelled", "timeout"] {
            let home = tempfile::tempdir().unwrap();
            let dir = Directory::create(&home.path().join("job")).unwrap();
            dir.write(Path::new("input.tar"), &tar("bin/tiny", b'0'))
                .unwrap();
            let checks = std::cell::Cell::new(0);
            let result = extract(
                &dir,
                Path::new("input.tar"),
                Path::new("prefix"),
                16,
                &|| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 5 {
                        Err(std::io::Error::other(reason))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(result.unwrap_err().to_string().ends_with(reason));
            assert_eq!(checks.get(), 5);
            assert!(!home.path().join("job/prefix/bin/tiny").exists());
            assert_eq!(
                std::fs::read_dir(home.path().join("job/prefix/bin"))
                    .unwrap()
                    .count(),
                0
            );
        }
    }
}
