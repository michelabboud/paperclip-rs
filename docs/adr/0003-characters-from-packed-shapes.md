# 0003 — Characters of agents are drawn from packed shapes

Date: 2026-12-25. Status: accepted.

## Context

The original draws the character of an agent with ClipLab, about 4,000 lines of TypeScript that make an SVG, and turns
that into a PNG with `sharp`. There are 18 color sets, 9 poses, 2 views and 11 sizes. Apart from the colors only 126
drawings are different.

## Decision

A script runs the original renderer once and packs the 126 drawings as shapes into one file of 242 KB, which is part of
the program. The server draws them with `tiny-skia` in the colors that are asked for. The shapes belong to the character
version `cap-v1`; other shapes need another version.

## Alternatives rejected

- **Port the renderer.** 4,000 lines to keep equal by hand, for pictures that never change within a version.
- **Keep SVG files and draw them with `resvg`.** About 20 more crates, one of them a month old, to read a format that
  only we write.
- **Ship all pictures as PNG.** 7,128 files, twice that with the dark background.

## Consequences

A change of the characters upstream means running `scripts/agent-avatars` again, which needs `bun` and the original
sources. The program itself needs neither.
