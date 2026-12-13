# Program: the features still missing from this port

Status: **running; wave 1 plans first.** Written 2026-12-14, at the owner's request for detailed plans that the small
model `muse-ember-1.1` can build from.
Dev mode: none recorded for this repository; the program assumes production.

The port serves 344 of the original's 1,172 HTTP routes; 828 are missing
([full list](../reports/2026-12-14-route-gap.md)). The original also has 354 tables and this port has 97. The original's
screens run in the browser and call these routes, so a screen works here once its routes do.

## Waves

| Wave | Missing routes | What it adds | Built by |
|---|---|---|---|
| 0. Groundwork | none | One test knows the newest migration instead of nine, so plans do not collide | coordinator |
| 1. Everyday views and personal settings | 143 | Sidebar, inbox, folders, recent tasks, agent settings history, org chart, live runs, routine history, project workspaces | small model |
| 2. Core work | 172 | Attachments, search, work products, queued comments, recovery actions, workspaces, cost reports, secrets at the original's addresses | small model; workspaces, secrets and sign-in by a strong model |
| 3. Tools and permissions | 216 | Tool catalog, profiles, policies, approvals, account sign-ins, plugin management, skill tests | strong model; read-only lists by the small model |
| 4. Automation and oversight | 122 | Status cards, summaries, attention, decision queues, responsibility views, workflows, built-in agents | small model; anything that starts an agent by a strong model |
| 5. Channels and outside services | 134 | Slack and other chats, email, voice, browser use, AI accounts | strong model |
| Proposed to leave out | 41 | Paperclip's hosted cloud, its test lab, its telemetry and its customer tools | nobody, until the owner says otherwise |

The approved plans for [GitHub sign-in](2026-12-13-github-sign-in-plan.md) and
[run identity](2026-12-13-run-identity-plan.md) belong to wave 3 and come before its other sign-ins.

## How a feature gets built

1. A strong model writes the plan: one file in `docs/plans/parity/`, following
   [the small-model guide](../guides/small-model-lanes.md). It holds every fact the builder needs, because the builder
   must not have to study the original.
2. The small model builds it in its own worktree, from that file only.
3. The coordinator reads the whole change, runs all checks and releases it.
4. Five to fifteen plans form a batch and get one independent deep review. A plan that touches rights, secrets, outside
   requests or agent starts is reviewed alone.

A plan holds at most about 12 routes and one migration, and never more than one new idea. Two plans that run at the same
time touch different files, apart from the short shared lists named in the guide.

**The format is proven first.** Plan P01 is built by `muse-ember-1.1` before the other plans are written. What the model
gets wrong changes the guide.

## Plans

| Plan | Covers | Status |
|---|---|---|
| [P01](parity/p01-sidebar-and-inbox.md) | Sidebar order, dismissed and snoozed inbox items: 7 routes | written 2026-12-14, not built |

## Threat sketch

- **A small model forgets a rights check:** every plan has a table of who gets which answer, and a test for each row.
- **It invents behavior:** a fact missing from the plan ends the work with a question, not a guess.
- **It weakens a test to make it pass:** existing tests may change only where the plan says so; the coordinator compares.
- **It runs something harmful:** it works in a worktree, without network access, without permission to commit.
