# P88 · Sign-ins to ChatGPT that ran out

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p88-renewed-sign-ins`, from P87 · **Next** a shared account in the setup test, then the rest of the costs

**What it is.** A sign-in to ChatGPT works for some days. The Codex program renews it while an agent works. When none did for a while, the page with the limits of plans (P73) only said that it cannot be
read. Now the server renews the sign-in for it. TS: `refreshQuotaCredential` in `services/ai-connections.ts`, `services/quota-windows.ts`.

**How.** When ChatGPT refuses the sign-in, the server exchanges its refresh token at `auth.openai.com`, saves the new sign-in, and asks once more. The page waits 20 seconds at most for this; the exchange goes on.

**Threats.** A refresh token works once. Whoever uses it has to save what comes back, else a person has to sign in again.
- The page is closed, or the server is updated in between. The exchange is work of its own, and the server ends only after it (75 seconds at most). Saving is tried three times.
- Two pages renew at once, or an agent gets the old sign-in just then. There is one turn for each account, for renewing and for lending it.
- An agent works with the sign-in already, and its program would be refused. While a run that may have it is waiting or working, or was called off and has not ended, or a test of settings has it, the page only says that it cannot be read now. So it is for ten minutes after a run broke off, as what that renewed may still have to be saved.
- Somebody signs in again meanwhile. It is saved only when the account still has the secret and version that were read. The other one is used then. Limits are shown only for the sign-in that they were read with.
- Somebody has the account of another person renewed. Only accounts are asked about that the person may work with, and that is looked up again before.
- A run waits for a renewal and is called off. It stops waiting then.
- Tokens in logs and answers. Only that it was renewed is filed.

**Parts.** `services/plan_renewal.rs`, `services/plan_limits.rs`, `services/ai_account_probe.rs` (the exchange), `services/agent_accounts.rs` (lending), db `may_be_lent`.

**Decisions.**
- **BI-a** When all tries to save fail, the new sign-in is lost, as in the original, which writes no second copy of it either.
- **BI-b** The turns are of one server. Two servers on one database are not supported yet anywhere here.

**Checks.** In `routes_subscriptions.rs` (renewed once for two pages at once, not taken from a run, refused), `ai_account_probe.rs` (the exchange with a server), and `plan_renewal.rs`.
