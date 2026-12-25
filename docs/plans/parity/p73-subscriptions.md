# P73 · What plans cost, and how much of them is used up

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. W2-31 of wave 2. TS: `services/subscriptions.ts`, `subscription-identity.ts`,
`subscription-refresh.ts`, `subscription-report.ts`, `quota-windows.ts`, `routes/costs.ts` (`/costs/subscriptions…`, `/costs/quota-windows`).

**Goal.** Whoever looks at costs sees what is paid by use and what a plan covers, what the plans cost by the month, whose they are, and how much of each is
used up now.

**Threat sketch.** Who: a member who is curious about the plan of somebody else, an admin, two people who change a price at once, and a provider that answers
late or nonsense. Through: the report, the ids of plans, and the credentials behind connections. They must not see or set the price of somebody's own plan,
have a credential asked about that is not shared with them, take over a plan with a token they wrote themselves, or have one seat counted twice.

**How.** A connection's credential is known by a digest, and leads to a subscription (migration 0176). Once the provider said whose it is, two that belong to
one seat become one, and a plan with a list price gets that as a guess. Each price is kept; the current one has the number of its subscription, which also
tells whether somebody else changed it meanwhile. Nothing is asked while the report is read: `…/refresh` has it looked up afterwards, for each account at
most every six hours.

**Decisions.**
- **SP-a** The price of somebody's own plan is only for its owners. Admins see and set those of shared connections. What ran on a plan is counted for all. As
  in TS.
- **SP-b** Who somebody is at OpenAI is only believed from the token that OpenAI just took, not from what stands beside it. As in TS.
- **SP-c** An account that no provider named is one for each credential. TS keeps it through an exchange of tokens; this server exchanges none yet.
- **SP-d** A token of OpenAI that ran out is told as `authentication_required`. TS exchanges it for a new one, which comes with signing in to plans.
- **SP-e** Half a percent of a limit of Claude is half a percent. TS takes numbers below 1 for shares of 1 and shows 50 percent.
- **SP-f** At most a million dollars for a price. Keys with limits get no answer.
- **SP-g** Whoever runs the server and is no member of the company sees the report and no accounts of it.
- **SP-h** While a server is held for an update nothing is looked up, and that is not told.

**Known limits.** Signing in to a plan is not here yet (`ai-connections/login`, `/local`), so that there are no such connections but those that an older
database has. Runs do not work with connections yet, so that no cost names its subscription: they are counted as not attributed.

**Checks.** Tests in `routes_subscriptions.rs`, `services/subscriptions.rs` and `services/plan_limits.rs`. No real provider was asked.
