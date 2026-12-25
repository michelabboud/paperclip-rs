# Dependency vetting: regex (2026-12-25)

Rule 1.5 record. A schema can say by a pattern what a text has to be like
(P62). The patterns come from programs and agents, so they are not trusted.

| Crate | Latest | MSRV | Finding |
| --- | --- | --- | --- |
| **regex** (taken) | 1.13.2 (2026-11-18) | 1.65 | MIT or Apache-2.0, by the Rust project, 426 million downloads in the last 90 days. |
| fancy-regex | | | Not looked at closer: it adds back references and looking around by going back, which is what makes a pattern hold up a server. |
| our own reader | | | Rejected: a pattern engine is easy to get wrong. |

Advisories at OSV: RUSTSEC-2022-0013 (GHSA-m5pq-gvj9-9vr8), a pattern that takes
very long to read, fixed in 1.5.5. None is open.

The engine (`regex-automata`, `regex-syntax`) was in `Cargo.lock` already
through `tracing-subscriber`. The one new entry is `regex` itself.

Use: only `is_match`, whose work is at most the length of the pattern times that
of the text. `find_iter` is not used, as it can take the square of that. A
pattern has at most 512 characters and 512 KB once it is made ready
(`size_limit`), and a text that is compared has at most 16,384.

Read live on 2026-12-25: crates.io, api.osv.dev, and the documentation of the
crate.
