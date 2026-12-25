# Dependency vetting: flate2 (2026-12-25)

Rule 1.5 record. Copies of the database are kept compressed (P68), as in the
original, since by default there is one for each hour of a week.

| Crate | Latest | MSRV | Finding |
| --- | --- | --- | --- |
| **flate2** (taken) | 1.1.11 (2026-11-06) | 1.67 | MIT or Apache-2.0, by the Rust project, 320 million downloads in the last 90 days. |
| zstd | | | Not looked at closer: it packs better and faster, but binds C code, and people open `.gz` with what every system has. |
| the program `gzip` | | | Rejected: not on every host. |

Advisories at OSV for `flate2` and `miniz_oxide`: none.

It was in `Cargo.lock` already, at the same version, with the engine it uses
without C code. Nothing new comes in.

Use: `GzEncoder` over a file, away from the threads that answer requests. The
server never unpacks anything with it; only a test does.

Read live on 2026-12-25: crates.io and api.osv.dev.
