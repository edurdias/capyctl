//! ADR 0044 / SPEC §15.3: bounded POSIX tar (and gzip-compressed tar) extraction,
//! no links or special files, with expansion and decompression-ratio bounds.
use super::{safe_fs::Directory, Error, Result};
use flate2::read::MultiGzDecoder;
use std::{
    cell::Cell,
    io::{self, Cursor, Read},
    os::unix::fs::PermissionsExt,
    path::Path,
    rc::Rc,
};

const MAX_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 64;
const MAX_DECOMPRESSION_RATIO: u64 = 64;
const RATIO_EXEMPT_BYTES: u64 = 1024 * 1024;
const MAX_TRAILING_PADDING: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compression {
    None,
    Gzip,
}

fn detect_compression(prefix: &[u8]) -> Result<Compression> {
    if prefix.len() >= 2 && prefix[0] == 0x1f && prefix[1] == 0x8b {
        return Ok(Compression::Gzip);
    }
    if (prefix.len() >= 6 && prefix[..6] == [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00])
        || (prefix.len() >= 4 && prefix[..4] == [0x28, 0xb5, 0x2f, 0xfd])
        || (prefix.len() >= 3 && &prefix[..3] == b"BZh")
    {
        return Err(Error::refuse("unsupported_archive_compression"));
    }
    Ok(Compression::None)
}

struct CheckedReader<'a, R> {
    inner: R,
    check: &'a dyn Fn() -> io::Result<()>,
    check_failed: Rc<Cell<bool>>,
}

impl<R: Read> Read for CheckedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Err(err) = (self.check)() {
            self.check_failed.set(true);
            return Err(err);
        }
        self.inner.read(buf)
    }
}

struct BoundedDecompressor<'a, R> {
    inner: R,
    compressed_bytes: u64,
    decompressed: u64,
    max_decompressed: u64,
    ratio_floor: u64,
    max_ratio: u64,
    check: &'a dyn Fn() -> io::Result<()>,
    check_failed: Rc<Cell<bool>>,
    refusal: Rc<Cell<Option<&'static str>>>,
}

impl<R: Read> Read for BoundedDecompressor<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Err(err) = (self.check)() {
            self.check_failed.set(true);
            return Err(err);
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            return Ok(0);
        }
        let Some(next) = self.decompressed.checked_add(n as u64) else {
            self.refusal.set(Some("disk_limit"));
            return Err(io::Error::other("disk_limit"));
        };
        if next > self.max_decompressed {
            self.refusal.set(Some("disk_limit"));
            return Err(io::Error::other("disk_limit"));
        }
        if next > self.ratio_floor
            && next > self.compressed_bytes.max(1).saturating_mul(self.max_ratio)
        {
            self.refusal.set(Some("archive_compression_ratio"));
            return Err(io::Error::other("archive_compression_ratio"));
        }
        self.decompressed = next;
        Ok(n)
    }
}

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
    check: &dyn Fn() -> io::Result<()>,
) -> Result<()> {
    extract_with_bounds(
        dir,
        input,
        output,
        limit,
        RATIO_EXEMPT_BYTES,
        MAX_DECOMPRESSION_RATIO,
        check,
    )
}

fn extract_with_bounds(
    dir: &Directory,
    input: &Path,
    output: &Path,
    limit: u64,
    ratio_floor: u64,
    max_ratio: u64,
    check: &dyn Fn() -> io::Result<()>,
) -> Result<()> {
    check()?;
    let mut file = dir.open_file(input)?;
    let compressed_bytes = file.metadata()?.len();
    let mut prefix = [0u8; 6];
    let mut prefix_len = 0usize;
    while prefix_len < prefix.len() {
        let n = file.read(&mut prefix[prefix_len..])?;
        if n == 0 {
            break;
        }
        prefix_len += n;
    }
    let compression = detect_compression(&prefix[..prefix_len])?;
    let chained = Cursor::new(prefix[..prefix_len].to_vec()).chain(file);
    match compression {
        Compression::None => extract_tar(dir, chained, output, limit, false, check),
        Compression::Gzip => {
            let check_failed = Rc::new(Cell::new(false));
            let refusal = Rc::new(Cell::new(None));
            let max_decompressed = limit
                .saturating_add((MAX_ENTRIES as u64).saturating_mul(1024))
                .saturating_add(MAX_TRAILING_PADDING);
            let checked = CheckedReader {
                inner: chained,
                check,
                check_failed: Rc::clone(&check_failed),
            };
            let decoder = BoundedDecompressor {
                inner: MultiGzDecoder::new(checked),
                compressed_bytes,
                decompressed: 0,
                max_decompressed,
                ratio_floor,
                max_ratio,
                check,
                check_failed: Rc::clone(&check_failed),
                refusal: Rc::clone(&refusal),
            };
            extract_tar(dir, decoder, output, limit, true, check).map_err(|err| {
                if let Some(code) = refusal.get() {
                    return Error::refuse(code);
                }
                if check_failed.get() {
                    return err;
                }
                match err {
                    Error::Io(io_err) => match io_err.kind() {
                        io::ErrorKind::UnexpectedEof => Error::refuse("truncated_archive"),
                        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
                            Error::refuse("corrupt_compressed_archive")
                        }
                        _ => Error::Io(io_err),
                    },
                    other => other,
                }
            })
        }
    }
}

fn extract_tar<R: Read>(
    dir: &Directory,
    mut archive: R,
    output: &Path,
    limit: u64,
    drain_trailing: bool,
    check: &dyn Fn() -> io::Result<()>,
) -> Result<()> {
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
        if entries > MAX_ENTRIES {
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
        keystone_config::engine_install::relative_path(name)?;
        if Path::new(name).components().count() > MAX_DEPTH {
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
    if drain_trailing {
        // Drain remaining end-of-archive zero padding to EOF so MultiGzDecoder
        // verifies the gzip CRC32 and ISIZE trailer.
        let mut trailing = 0u64;
        let mut buf = [0u8; 8192];
        loop {
            check()?;
            let n = archive.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if buf[..n].iter().any(|&b| b != 0) {
                return Err(Error::refuse("unsafe_archive"));
            }
            trailing = trailing
                .checked_add(n as u64)
                .filter(|&total| total <= MAX_TRAILING_PADDING)
                .ok_or_else(|| Error::refuse("unsafe_archive"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression as GzCompression};
    use std::io::Write;

    fn tar_with_content(name: &str, kind: u8, content: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000700\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", content.len()).as_bytes());
        header[148..156].fill(b' ');
        header[156] = kind;
        let checksum: u64 = header.iter().map(|&b| u64::from(b)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        let mut bytes = header.to_vec();
        bytes.extend_from_slice(content);
        let pad = (512 - content.len() % 512) % 512;
        bytes.resize(bytes.len() + pad, 0);
        bytes.resize(bytes.len() + 1024, 0);
        bytes
    }

    fn tar(name: &str, kind: u8) -> Vec<u8> {
        tar_with_content(name, kind, b"ok\n")
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), GzCompression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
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
            let checks = Cell::new(0);
            let result = extract(
                &dir,
                Path::new("input.tar"),
                Path::new("prefix"),
                16,
                &|| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 5 {
                        Err(io::Error::other(reason))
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

    #[test] // T57 / ADR 0044: gzip-compressed tar extraction enforces limits, ratio cap and trailer integrity.
    fn bounded_gzip_archive_extracts_valid_payload_and_refuses_bombs_and_corruption() {
        let home = tempfile::tempdir().unwrap();
        let dir = Directory::create(&home.path().join("gzip")).unwrap();

        // Valid .tar.gz extracts cleanly with exact permissions.
        let valid = gzip(&tar("bin/python3", b'0'));
        dir.write(Path::new("valid.tar.gz"), &valid).unwrap();
        extract(
            &dir,
            Path::new("valid.tar.gz"),
            Path::new("interpreter"),
            16,
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(
            dir.read(Path::new("interpreter/bin/python3"), 16).unwrap(),
            b"ok\n"
        );
        assert_eq!(
            dir.open_file(Path::new("interpreter/bin/python3"))
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        // Symlink inside .tar.gz is still refused.
        let symlink_gz = gzip(&tar("bin/link", b'2'));
        dir.write(Path::new("link.tar.gz"), &symlink_gz).unwrap();
        assert!(extract(
            &dir,
            Path::new("link.tar.gz"),
            Path::new("rejected-link"),
            16,
            &|| Ok(()),
        )
        .unwrap_err()
        .to_string()
        .contains("unsafe_archive"));

        // Decompression bomb (>1 MiB of zeros compressing to ~2 KiB -> ratio >> 64:1) is refused.
        let bomb_tar = tar_with_content("bin/bomb", b'0', &vec![0u8; 2 * 1024 * 1024]);
        let bomb_gz = gzip(&bomb_tar);
        assert!(bomb_gz.len() < 8 * 1024);
        dir.write(Path::new("bomb.tar.gz"), &bomb_gz).unwrap();
        let err = extract(
            &dir,
            Path::new("bomb.tar.gz"),
            Path::new("rejected-bomb"),
            16 * 1024 * 1024,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("archive_compression_ratio"),
            "unexpected error: {err}"
        );
        assert!(!home.path().join("gzip/rejected-bomb/bin/bomb").exists());

        // Disk limit is enforced before writing an oversized compressed entry.
        let medium_tar = tar_with_content("bin/big", b'0', &[b'a'; 64]);
        dir.write(Path::new("big.tar.gz"), &gzip(&medium_tar))
            .unwrap();
        let err = extract(
            &dir,
            Path::new("big.tar.gz"),
            Path::new("rejected-disk"),
            16,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("disk_limit"), "unexpected: {err}");

        // Corrupted gzip CRC trailer is refused when draining end-of-archive blocks.
        let mut corrupt = valid.clone();
        let last = corrupt.len() - 5;
        corrupt[last] ^= 0xff;
        dir.write(Path::new("corrupt.tar.gz"), &corrupt).unwrap();
        let err = extract(
            &dir,
            Path::new("corrupt.tar.gz"),
            Path::new("rejected-corrupt"),
            16,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("corrupt_compressed_archive"),
            "unexpected: {err}"
        );

        // Unsupported compression formats (xz, zstd, bzip2) fail explicitly.
        for (name, magic) in [
            ("x.tar.xz", &[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00][..]),
            ("x.tar.zst", &[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x00][..]),
            ("x.tar.bz2", b"BZh91AY"[..].as_ref()),
        ] {
            dir.write(Path::new(name), magic).unwrap();
            let err = extract(
                &dir,
                Path::new(name),
                Path::new(&format!("rejected-{name}")),
                16,
                &|| Ok(()),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("unsupported_archive_compression"),
                "{name}: {err}"
            );
        }
    }
}
