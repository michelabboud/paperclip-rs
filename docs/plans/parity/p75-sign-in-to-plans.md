# P75 · Sign in to a plan of Claude, ChatGPT or Grok

Status: landed 2026-12-25 (eee758e). Written 2026-12-25. Mode: production. TS: `services/local-ai-login.ts`, `local-ai-browser-login.ts`, `local-ai-credentials.ts`,
`local-ai-login-policy.ts`, `setup-token-parse.ts`, `device-login-parse.ts`, `browser-login.ts`, and `/ai-connections/local…` and `/ai-connections/login…`
of `routes/ai-connections.ts`.

**Goal.** Somebody without a key signs in to their plan in the browser, and the company has an AI connection of it, which agents work with (P74).

**Threat sketch.** Who: a member who wants the plan of somebody else, somebody who is sent a link that is not of the provider, another user of this machine,
and many at once. Through: the ids of attempts, what a program shows, its folder, and the programs that are started. They must not see or finish the sign-in
of somebody else, be led to another address, find a sign-in in a file or a log, have the sign-in of the server's user taken or changed, or fill the machine.

**How.** An attempt (migration 0177) belongs to one person and one account. The program of the provider runs at a terminal of its own, in a folder that only
the server's user can read, with none of the keys of the server. What it shows is read for the address of the provider and its code, and is neither kept nor
logged. Claude also asks for the code from its page, once. When the program has a sign-in, the provider is asked about it, and the account is saved in the
same step that ends the attempt. Then its folder goes. An attempt lasts half an hour, its program at most a quarter.

| Address | Does |
| --- | --- |
| `POST …/ai-connections/local/attempts` | starts, or goes on; `restart` begins anew |
| `POST …/local/check` | how far it is: link, code, ready |
| `POST …/local/attempts/{id}/code` | gives Claude the code |
| `POST …/local` | saves the account; asked again, it tells the same |
| `DELETE …/local/attempts/{id}` | calls it off |
| `GET …/ai-connections/login/{id}`, `…/setup` | what came of it, and what it is for |

**Decisions.**
- **PS-a** A terminal comes from the system itself. TS starts Python for it, which this server does not need.
- **PS-b** Only addresses of the provider are shown. What else is on the screen may change: the programs were tried as they are in December 2026 (Claude Code
  2.1.358, Codex 0.180.0, Grok with its menu), up to the link.
- **PS-c** The programs get the few variables that say how to run on this machine. TS gives them all of the server's, with the known keys left empty.
- **PS-d** At most eight at once, and three of one person. TS has no limit.
- **PS-e** An attempt whose time is up does not stand in the way of a new one.
- **PS-f** Servers that are open to the internet do not offer it, unless they have a trusted host for programs, as in TS. `/api/health` says so.
- **PS-g** The provider is asked once about the same sign-in, not each time somebody looks. After it refused one, it is asked again only after some seconds.
- **PS-h** Starting, saving and calling off go on to their end when whoever asked for it goes away. What an attempt had goes when it has ended, at the latest a
  minute later.

**Known limits.** Google (Antigravity) is not here. Sign-ins of other machines (sandboxes) neither. A plan of Claude cannot be verified, as its token may
only be used for answers.

**Checks.** Tests with programs that do as the real ones do, in `routes_plan_sign_ins.rs`, and of real screens in `services/sign_in_screens.rs`. Nobody signed
in to a real plan.
