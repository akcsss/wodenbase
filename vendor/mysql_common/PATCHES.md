# Local mysql_common maintenance

This directory contains the verified crates.io mysql_common 0.37.3 release.
The upstream archive checksum and repository are recorded in `UPSTREAM.json`.
Both upstream licenses are retained. `Cargo.toml.orig` is the unmodified
upstream manifest for provenance; Cargo uses the patched `Cargo.toml`.

The local patch upgrades the optional binlog zstd dependency from 0.13 to
0.14.3. This removes the vulnerable zstd/zstd-safe/zstd-sys dependency chain
reported by RUSTSEC-2026-0391, RUSTSEC-2026-0398, RUSTSEC-2026-0403, and
RUSTSEC-2026-0410.

Both the root package and vendored mysql client resolve to this directory.
Upstream updates must review and reapply this dependency patch until the
maintained upstream release uses the fixed compression dependencies.

The build script declares its Rust inputs explicitly instead of relying on
Cargo's implicit whole-package fingerprint. The Unix `test` feature also watches
the C++ wrapper sources. The ordinary empty build script no longer causes
consumer rebuilds when unrelated package files change; protocol and binlog
behavior is unchanged.

Server version prefixes, PEM envelopes and textual date/time fields use
bounded byte parsing instead of the regex dependency. Keep these paths in
sync with upstream when updating the vendor snapshot. Run
`cargo nextest run --test protocol_text --features chrono` from this directory
to exercise these public APIs without the upstream C++ decimal harness.
