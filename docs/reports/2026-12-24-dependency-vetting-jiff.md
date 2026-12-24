# Dependency vetting: jiff (2026-12-24)

Rule 1.5 record. A routine's schedule is read on the clock of its own time
zone, which needs IANA time zone data. The `time` crate this repo uses has
none.

| Crate | Latest | MSRV | Finding |
| --- | --- | --- | --- |
| **jiff** (taken) | 1.1.1 | 1.85 | Unlicense or MIT, repository active today, no advisory at OSV. Already in `Cargo.lock` through `rmcp`. |
| chrono-tz | 0.10.4 | 1.65 | RUSTSEC-2026-0555: unmaintained; the advisory itself names jiff as the replacement. Also needs chrono. |
| time-tz | 4.1.1 | none | No advisory. Works on `time` types, but its data only changes with a new release of the crate, and it reads no system data on Linux in the way we want. |
| our own reader | | | Rejected: zone files, their footers and aliases are easy to get wrong. |

Read live on 2026-12-24: versions and MSRV from the sparse index at
`index.crates.io`, advisories from `api.osv.dev`, activity from GitHub.
The crates.io API answered 429, so download counts were not looked at.

Features: `default-features = false` with `std`, `tzdb-zoneinfo` and
`tzdb-bundle-always`. The system's data is used first, so that it follows
system updates; the copy built in serves machines without any, such as small
containers. jiff itself uses only one of the two, so we ask the copy for
names the system does not have (some leave out older ones, such as
`Asia/Calcutta`). That copy (`jiff-tzdb` 1.0.0, no dependencies) is the one new
entry in the lock file. Names are looked up in the list of zones, never
opened as a path.

Only the offset of a zone at a moment is asked for. Times stay `time` types
everywhere else.
