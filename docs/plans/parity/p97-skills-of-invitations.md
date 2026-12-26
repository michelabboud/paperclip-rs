# P97 · What an invited agent reads before it joins

Status: landed 2026-12-26 (729c5a5). Written 2026-12-26. Mode: production. **Lane** `lane/p97-skills-of-invitations`, from P96 · **Next** entries for tasks that nobody works on any more (recovery actions)

**What it is.** The instructions of an invitation send an agent to a skill and to a test of its address. Both answer 404 here, as do the lists of skills that the command line reads. TS: `routes/access.ts`.

**Addresses.**
- `GET /invites/:token/skills/index` and `/invites/:token/skills/paperclip`: with the token alone, until it is revoked or over; also after somebody used it, like the instructions.
- `GET /invites/:token/test-resolution` (`url`, `timeoutMs`): asks that address with HEAD and says whether it answered.
- `GET /skills/available`, `/skills/index`, `/skills/:name`: for all who are signed in.

**Threats.**
- Somebody with a token looks around in the network of the server. Only addresses on the internet are asked, on every kind of server; the name is resolved once and that address is used; no redirect is followed; the usual limit of 20 requests in a minute for each caller counts.
- Somebody reads files of the host. Texts come from the program itself, never from a folder.
- The token gets into the log of requests. It is taken out as for the other addresses. So is the address that is tested, which can hold a secret of its own.

**Decisions.**
- **IS-a** (differs from TS) TS first looks in `~/.claude/skills` of its own user for a skill of that name, and gives that text to anybody. Here only what comes with Paperclip is given.
- **IS-b** (differs from TS) Names of skills on the host are listed only for administrators of the server, as on the page of an agent.

**Checks.** `routes_invite_skills.rs`, `lib.rs`.

## After the review

- A name and password in the address that is tested are not sent. TS does not send them either.
- `::/96` and `fec0::/10` count as private, for every address that the server is asked to call.
- What an administrator sees of the skills of the host has a test.
