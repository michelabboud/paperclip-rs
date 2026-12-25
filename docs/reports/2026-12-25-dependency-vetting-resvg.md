# Dependency vetting: resvg (2026-12-25)

Rule 1.5 record. `org.png` is the org chart with the names of agents, which can be in any script.

| Crate | Latest stable | Finding |
| --- | --- | --- |
| **resvg** 0.50.0 (taken, 2026-11-11: text and system fonts only) | 0.51.0, 2026-12-07 | Apache-2.0 or MIT, kept by the Linebender group, 28.8 million downloads in 90 days, no advisory at OSV. Uses `tiny-skia` and `roxmltree`, which are here already. 0.51 is newer, but brings `filtra`, a crate that is one month old; take it when that has settled. |
| parley 0.14.0 with tiny-skia | 0.14.0, 2026-12-02 | Would lay out the texts; shapes, shadows and gradients would be ours. More code for the same picture. |
| headless browser | | A second program on each host. |
| libvips, as in TS | | A C library to install on each host. |

For the agents' characters `resvg` was turned down ([vetting](2026-12-25-dependency-vetting-pictures.md)), because they
are fixed shapes without text. Here the text is the reason: fallback fonts, joined letters and right-to-left names.

24 crates are new in the lock file: `bytemuck_derive`, `data-url`, `euclid`, `float-cmp`, `font-types`,
`fontconfig-parser`, `fontdb`, `harfrust`, `imagesize`, `kurbo`, `pico-args`, `polycool`, `read-fonts`, `resvg`, `rgb`,
`simplecss`, `siphasher`, `skrifa`, `slotmap`, `svgtypes`, `unicode-script`, `unicode-vo`, `usvg`, `xmlwriter`. All are
MIT, Apache-2.0 or Zlib, each has at least 18 million downloads in 90 days, and OSV has no advisory for the versions in
the lock file.

The SVG that it reads is always our own (`services/org_picture.rs`), and support for pictures within an SVG is off.

Read live on 2026-12-25 from `crates.io` and `api.osv.dev`.
