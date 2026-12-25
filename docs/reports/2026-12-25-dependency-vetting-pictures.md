# Dependency vetting: image and tiny-skia (2026-12-25)

Rule 1.5 record. Agents have drawn characters, and a picture that somebody uploads is decoded and made anew.

| Crate | Latest stable | Finding |
| --- | --- | --- |
| **image** 0.25.10 (taken: jpeg, png, webp only) | 0.25.10, 2026-03-10 | MIT or Apache-2.0, 115 million downloads in 90 days, the usual choice. Its advisories are old and fixed since 0.23.12. Lets the caller limit size and memory. |
| **tiny-skia** 0.12.0 (taken: std, simd) | 0.12.0, 2026-02-02 | BSD-3-Clause, 50 million downloads in 90 days, a port of the part of Skia that fills paths. No advisory. |
| resvg 0.51.0 | 0.51.0, 2026-12-07 | Would draw the SVG itself. Rejected: about 20 more crates, among them `filtra`, one month old. See ADR 0003. |
| libvips, as in TS | | A C library to install on each host. |

New in the lock file besides the two: `arrayref`, `arrayvec`, `bytemuck`, `byteorder-lite`, `fdeflate`, `image-webp`
0.2.5, `miniz_oxide` 0.8.9 (a second version), `moxcms` 0.8.2, `png` 0.18.1, `pxfm` 0.2.3, `quick-error`, `strict-num`,
`tiny-skia-path` 0.12.0, `zune-core`, `zune-jpeg` 0.5.19. OSV was asked for all 17 at the
versions in the lock file and knows no advisory.

Uploads are limited before they are decoded: 512 KB, 16 megapixels, 16,384 pixels on a side, two at once. The memory
limit of `image` (256 MB) does not reach its WebP decoder, which makes a frame before it compares the frame with the
picture, so `agent_pictures.rs` reads the sizes of the frames itself.

Read live on 2026-12-25 from `crates.io` and `api.osv.dev`.
