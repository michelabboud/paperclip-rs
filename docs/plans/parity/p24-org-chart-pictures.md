# P24 The org chart as a picture

Status: landed 2026-12-25 (b42bf85), written 2026-12-25. Follows P31 and [P04](p04-org-chart-data.md). TS: `routes/org-chart-svg.ts`,
`routes/agents.ts` (`org.svg`, `org.png`).

## Goal

Who may read a company gets its org chart as a picture of 1280 by 640, as SVG or PNG, in one of five styles. The export
page shows it.

## Threats

- Agents choose names, and the SVG is opened in a browser: a name must stay text.
- A company may have many agents, or a line of them that is very long: neither may take much time or the whole stack.
- A name may have letters of many fonts, or some that no font has: the fonts must not be searched for each.
- Drawing a PNG takes a processor for a while.

## Steps

1. `services/org_picture.rs`: who is shown, where the cards are, five styles from one table, and the PNG with `resvg`.
2. `org.svg` and `org.png` in `routes_org_chart.rs`, read by who reads `org`.

## What differs from TS

- **OP-a** The icon and the label of an agent come from its role. TS searches the text of the role, so a `ceo` or `cto`
  with another name than that is an "Agent" there.
- **OP-b** Teams that are shown as dots, and "+3 more", look the same in all styles. TS draws them as agents in two of
  them.
- **OP-c** From 21 agents on, those who work for nobody are cut to six as well, and below ten levels all are dots. At
  most 80 dots are on a card. TS draws them all.
- **OP-d** A name is shown up to 60 letters.
- **OP-e** Above several heads is "Organization, Company", not "Organization, Agent".
- **OP-f** Two PNGs are drawn at once. Who waits for more than 10 seconds gets 503.
- **OP-g** Names in a PNG need fonts on the server, as in TS. Without any the server warns and draws no names (see `RUNBOOK.md`).
- **OP-h** A picture takes letters from twelve fonts beside the usual one at most.

The picture in the export of a company is in the backlog.

Tests: `services/org_picture.rs`, `routes_org_chart.rs`.
