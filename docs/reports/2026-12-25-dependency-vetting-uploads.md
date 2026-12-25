# Dependency vetting: multer and roxmltree (2026-12-25)

Rule 1.5 record. Uploads are forms with files (`multipart/form-data`), and an uploaded SVG must be made safe.

| Crate | Latest stable | Finding |
| --- | --- | --- |
| **multer** 3.1.0 (taken, through the `multipart` feature of axum 0.8.9) | 3.1.0 | MIT, maintained by the author of Rocket, 4.0 is a release candidate. No advisory at OSV. 47 million downloads in 90 days. |
| **roxmltree** 0.21.3 (taken) | 0.21.3, 2026-12-11 | MIT or Apache-2.0, `forbid(unsafe_code)`, one dependency (`memchr`, already here), no advisory at OSV, 68 million downloads in 90 days. Reads into a tree with resolved namespaces, limits entities and nodes, fetches nothing. Deep nesting no longer overflows the stack since 0.21.2, so an older one must not be used. |
| quick-xml 0.43.0 | 0.43.0 | Well kept, but an event reader: we would track open elements and namespaces ourselves. RUSTSEC-2026-0194 and -0195 are fixed in 0.41. |
| ammonia | | Cleans HTML, not SVG. |
| our own parser | | Rejected: where two parsers see a text differently, a script gets through. |

The cleaner is ours (`services/svg.rs`): it writes the picture anew from the tree, with a list of allowed elements. The
result is also served as a download with a sandbox policy, so a gap in the list is not enough to run a script here.

New in the lock file besides the two, all through multer: `encoding_rs` 0.8.44 and `multiversion_no_op` 1.0.0 (both by
Henri Sivonen of Mozilla; the second is one macro that returns its input) and `core_detect` 1.0.0 (by Thom Chiovoloni,
finds what the processor can do, no build script). No advisories.

Read live on 2026-12-25 from `crates.io`, `api.osv.dev` and GitHub, and from the sources of roxmltree, core_detect and
multiversion_no_op.
