# Status: Bounded gzip decompression for strict interpreter, tool, and native archives — 2026-12-08 (branch `feat/strict-compressed-archives`)

`capyctl-agent`'s `engine_install::archive::extract` now accepts gzip-compressed POSIX tar archives (`.tar.gz` / `.tgz`, detected via gzip magic bytes) in addition to uncompressed POSIX tar archives, using pure-Rust `flate2` (`rust_backend` / `miniz_oxide`, no C library dependencies).

All existing ADR 0044 tar invariants remain enforced (regular files and directories only; no symlinks, hard links, special files, or extension headers; bounded entry count, path depth, and regular-file disk limit; no path traversal; cancellation and deadline checks inside streaming). Gzip decompression adds a 64:1 decompression-ratio cap (after a 1 MiB small-archive grace floor) refusing with `archive_compression_ratio`, drains trailing end-of-archive zero padding to EOF so gzip CRC32 and ISIZE trailers are verified (`corrupt_compressed_archive` / `truncated_archive`), and explicitly refuses unsupported compression formats (`xz`, `zstd`, `bzip2`) with `unsupported_archive_compression`.

CPU and Fake-engine tests are not native engine qualification.

# Release note: Engines

- **Accept gzip-compressed `.tar.gz` archives in strict and native-archive installs.** Locked interpreter/tool payloads and `native_archive` artifacts now accept gzip-compressed POSIX tar archives with regular-file/directory restrictions, expansion limits, trailer verification, and a 64:1 decompression-ratio cap.
