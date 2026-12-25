# Dependency vetting: resvg (2026-12-25)

Rule 1.5 record. `org.png` is the org chart with the names of agents, which can be in any script.

| Crate | Latest stable | Finding |
| --- | --- | --- |
| **resvg** 0.50.0 (taken, 2026-11-11: text, system fonts, and pictures for emoji) | 0.51.0, 2026-12-07 | Apache-2.0 or MIT, kept by the Linebender group, 28.8 million downloads in 90 days, no advisory at OSV. Uses `tiny-skia` and `roxmltree`, which are here already. 0.51 is newer, but brings `filtra`, a crate that is one month old; take it when that has settled. |
| **skrifa** 0.49.0 (taken, the version that resvg uses) | 0.50.0, 2026-11-10 | MIT or Apache-2.0, kept by the font team of Google, 56 million downloads in 90 days, no advisory. Tells which letters a font has, so that this is read once and not for each letter of a name, as resvg does by itself. |
| parley 0.14.0 with tiny-skia | 0.14.0, 2026-12-02 | Would lay out the texts; shapes, shadows and gradients would be ours. More code for the same picture. |
| headless browser | | A second program on each host. |
| libvips, as in TS | | A C library to install on each host. |

For the agents' characters `resvg` was turned down ([vetting](2026-12-25-dependency-vetting-pictures.md)), because
they are fixed shapes without text. Here the text is the reason: fallback fonts, joined letters and right-to-left
names.

27 crates are new in the lock file: `bytemuck_derive`, `color_quant`, `data-url`, `euclid`, `float-cmp`, `font-types`,
`fontconfig-parser`, `fontdb`, `gif`, `harfrust`, `imagesize`, `kurbo`, `pico-args`, `polycool`, `read-fonts`,
`resvg`, `rgb`, `simplecss`, `siphasher`, `skrifa`, `slotmap`, `svgtypes`, `unicode-script`, `unicode-vo`, `usvg`,
`weezl`, `xmlwriter`. All are MIT, Apache-2.0 or Zlib, each has at least 18 million downloads in 90 days, and OSV has
no advisory for the versions in the lock file.

The SVG that it reads is always our own (`services/org_picture.rs`) and names no pictures. Pictures are on for the
fonts whose emoji are such. Mapping font files into memory (`memmap-fonts`) is off: a font that is replaced meanwhile
could stop the server.

Read live on 2026-12-25 from `crates.io` and `api.osv.dev`.
