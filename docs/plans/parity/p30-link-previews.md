# P30 Previews of linked pull requests

Status: landed 2026-12-25 (b42bf85), written 2026-12-25. TS: `routes/link-previews.ts`, `services/link-previews.ts`,
`services/link-preview-store.ts`, `services/github-link-preview.ts`, `packages/shared/src/link-preview.ts`.

## Goal

A link to a pull request at github.com in a task or a comment is shown with its title, its author and whether it is
open, a draft, merged, closed or in conflict. A page asks at once for all that is known already, and then for each link
that is not.

## Threats

- Whoever writes a text chooses the link. The server must not be led to any other address by it.
- Which pull requests somebody may see differs from person to person. What one saw must not be shown to another, nor be
  asked for with a credential that the reader may not use.
- A sign-in at another GitHub must not be sent to github.com.
- A page with many links must not hold up the server, nor use up what GitHub allows in an hour.

## Steps

1. Migration 0156 and `link_previews.rs` in the database crate: for each person at most 1,000, for 30 days.
2. `services/link_previews.rs`: which links are known, with what to ask, what is kept.
3. `external_object_refresh.rs` asks GitHub, as for the objects of tasks, now with a given credential.
4. `routes_link_previews.rs`: `link-preview` and `link-previews/cached`, 600 requests a minute for each person.

## What differs from TS

- **LP-a** Who may use no credentials of the company, as a viewer, is shown public repositories only. TS asks with the
  token of the company for them too.
  The same holds for who has no GitHub sign-in in a company that has a GitHub connection, where TS shows nothing.
- **LP-b** All GitHub sign-ins that a person may use are tried, three at most, until one sees the pull request. TS takes
  their own one, and shows nothing if there are several accounts.
- **LP-c** The environment of the server (`GITHUB_TOKEN`) is not used, as for the objects of tasks.
- **LP-d** What was seen is kept in the database alone, not in memory too.
- **LP-e** When 32 are being asked for, a further one is answered with what was known before.

- **LP-f** When GitHub refuses, or no sign-in could be used, what was seen before is forgotten until the next lookup that
  works. TS goes on showing it.

Tests: `routes_link_previews.rs`, `services/link_previews.rs`, `link_previews.rs` in the database crate.
