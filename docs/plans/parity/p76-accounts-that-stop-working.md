# P76 · AI accounts that stop working

Status: landed 2026-12-25 (eee758e). Written 2026-12-25. Mode: production. **Lane** `lane/p76-accounts-that-stop-working`, from P75 · **Next** P77 (accounts that are used up)

**What it is.** A run whose program is told by its provider that the sign-in does not work ends with a code for that. The account is marked, so that no other run
is started with it. Whoever the run worked for gets a request in the task. When they sign in again and say so there, the agent goes on. TS:
`ai-auth-failure.ts`, `ai-connections.ts` (`markAuthenticationFailed`), `connection-intents.ts` (purpose `ai`), `routes/agents.ts` (`…/adopt`).

**Threats.**
- An agent makes its run fail so that a shared account is marked. What is known to come from standard error, where tools write too, only
  counts when it asks to sign in; an agent can still make its program say that. Whoever made the account signs in again; nothing is lost.
- A run that ends late marks an account that has a new sign-in. The mark needs the same secret in the same version as the run was lent.
- Somebody else answers the request. Only the person it is for can, and they need an account of their own or the one the agent names.
- An agent is given settings by somebody who may not change them. Taking an account over needs the same right as changing the agent.

**Parts.**
| Part | Where |
|---|---|
| Whether a program was refused | `services/signed_out.rs` |
| Marking, asking, what an agent works with | `services/account_requests.rs`, db `refuse_ai_sign_in` |
| The answers to a request | `routes_connection_intents.rs`: `setup-options`, `complete`, `POST /api/agents/{id}/connection-intents/{id}/adopt` |
| When it happens | `services/heartbeat.rs` at both ends of a run, `services/setup_test.rs` |

**Codes.** `claude_auth_required` and the like, `refresh_token_reused`, `refresh_token_expired`, `refresh_token_invalidated` as in TS;
`configuration_incomplete` with `configurationIncomplete.reason = ai_connection_unavailable` when there was no account to start with.

**Decisions.**
- **AW-a** The account is marked before the run is over, as the next one could begin right then. TS does it after.
- **AW-b** Standard error only counts for words that ask to sign in: servers with tools write there about sign-ins of their own. TS also takes other words there. Lines of
  an error that a program took from standard error (Hermes, the ACP engine) are treated the same.
- **AW-c** Programs for which TS knows no such words (Grok, OpenCode, Pi, Hermes) are judged by why they say they failed.
- **AW-d** Settings that do not go with an account end the run without a request, as signing in does not help.
- **AW-e** To take an account over, the agent says hello with it first, as in TS. A program with another name than usual is not asked.

- **AW-f** Two runs can have the same sign-in of a plan, and the first that renews it ends that of the other. When the provider says so
  (`refresh_token_reused`) and another run still works with the account, it is not marked (only Codex has a word for that), and a sign-in that is renewed takes the mark away. TS marks it, and then does not save the renewed one.

**Known limits.** When an account is taken over, its install and the answer to the request are two steps: when the second fails, asking again goes on from there. Pools, and agents that are set up without a run, are not here. A request is not taken back when the person signs in elsewhere.

**Checks.** `services/signed_out.rs`, and whole runs with programs that do as the real ones do in `services/account_requests.rs`.
