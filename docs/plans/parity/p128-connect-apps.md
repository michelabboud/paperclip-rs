# P128 · Connecting an app saves what a call needs

Status: running. Written 2026-12-26. Lane `lane/p128-connect-apps`, on top of P126. Mode:
production. TS: `tool-access.ts` (`connectGalleryApp`, `refreshCatalog`,
`checkConnectionHealth`), `connection-methods.ts`, `remote-url-credentials.ts`,
`mcp-remote-headers.ts`.

## What

Somebody connects an app from the gallery or gives the address of a server, and its tools
can be called right away. Until now the keys were saved in a way that no call could use,
and looking for new tools or at the health of a connection always failed.

- `services/app_setup.rs`: which settings an app takes, where each of them goes, and which
  headers may be sent.
- `services/app_connecting.rs`: asks the server with the new keys, then saves the app, its
  connection, the sign-in and the tools.
- `services/tool_server_http.rs` lists the tools of a server, page by page.
- `POST /tool-connections/{id}/catalog/refresh` and `/health-check` ask the server.
- A new key of the company goes into the sign-in that calls use.

## Threats

| Who | Through what | What they would get | Held by |
|---|---|---|---|
| who made a connection | its address, before a manager enters a key there | that key | the address is looked at before a key is sent or saved |
| who sets a connection up again | another address, with the saved keys | the saved keys | only who manages connections, or signed in alone, may change the address |
| a member | a key of their own | nothing of others: it is saved as theirs, and never on the connection | |
| anybody who sees a connection | an address with a key in it | the key | the whole address is kept as a secret, the rest is shown |
| a tool server | a list without an end | our memory | size, pages and time have an end |
| who connects | headers of their own | a request that means something else | headers that steer a request are refused |

## Decisions

- **QR-a** (differs from TS) A key that the server does not take is refused with 422
  `app_credentials_refused`, and nothing is saved. TS saves first and cleans up.
- **QR-b** (as TS) `saveDraft` saves without asking the server.
- **QR-c** (differs from TS) Everybody may look at the health of a personal connection,
  each with their own sign-in. Otherwise that and looking for new tools is for its maker
  and for those who manage connections.

- **QR-d** (differs from TS) A new key goes only to a known app, or to an address from
  somebody who manages connections or whose own key it is. So when whoever connected a
  server has left or never managed connections, it is connected anew instead of getting
  another key, also when somebody who does corrected its address.
- **QR-e** (differs from TS) A new key takes the place of a saved one that is sent under
  the same name.

## Not here

- When the database fails halfway through saving, secrets that nothing uses or a draft
  that is switched off are left.

- Signing in on a page of the app works for GitHub only until P129.
- Agents' runs do not get the gateway of the company by themselves until P127.

**Checks.** `services::app_setup::tests`, `services::app_connecting::tests`,
`routes_tool_gallery::tests`, `routes_tool_onboarding::tests`.
