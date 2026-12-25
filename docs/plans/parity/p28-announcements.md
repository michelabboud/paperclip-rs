# P28 News on the board

Status: landed 2026-12-25 (b42bf85), written 2026-12-25. TS: `routes/announcements.ts`, `services/announcement-feed.ts`,
`services/announcement-animation.ts`, `services/announcements.ts`, `packages/shared/src/announcements.ts`,
`doc/ANNOUNCEMENTS.md`.

## Goal

The board shows one card with news of the maker of Paperclip, with a picture and perhaps an animation. Each person closes
it for themselves. The operator can turn it off, or have another feed.

## Threats

- The feed is on another server. Whoever changes it could show anything to all instances: a script, a link to an API, a
  form. The animation is HTML that is served from the address of the instance.
- The address of the feed or a redirect of it could lead into the network of the instance.
- A feed that is slow or gone must not hold up the board.
- What an instance asks for must say nothing about it or its people.

## Steps

1. Migration 0157 and `announcements.rs` in the database crate: which cards there were, and who closed them.
2. `services/announcement_feed.rs`: reads and checks the feed, the picture and the animation, and keeps one of each.
3. `routes_announcements.rs`: `current`, `image`, `animation`, `dismiss`, for people only.

## What differs from TS

- **AN-a** An animation is checked by a small reader of our own, which takes only plainly written tags and refuses all
  else, comments and attributes without quotes too. TS has DOMPurify mend it and compares. It is sent as it came.
- **AN-b** The version that a card asks for is compared with the version of this port, so a card for a later version of
  Paperclip is not shown.
- **AN-c** An address of the feed that is not allowed is told in the log once, at the start, and turns the feed off.

Tests: `services/announcement_feed.rs`, `routes_announcements.rs`.
