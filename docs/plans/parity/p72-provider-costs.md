# P72 · What a provider says that projects cost

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. W2-29 of wave 2. TS: `services/provider-billing-import.ts`, `routes/costs.ts`
(`/accounting/provider-costs/import`), `providerMetadata` of secrets.

**Goal.** An admin has the server read from OpenAI or Anthropic what the projects or workspaces of the company really cost, day by day, so that it stands
beside what runs reported. Reading the same days again changes only what the provider corrected.

**Threat sketch.** Who: a member who is no admin, an admin who names a wrong secret, two imports at once, and a provider (or somebody between) that answers
nonsense. Through: the id of a secret, and the report. They must not have a secret sent to somebody it is not for, book a day twice, undo a newer report, or
make sums that break all others.

**How.** A secret says what it is for (`providerMetadata.providerBilling`: provider and account; migration 0175). Only then its value goes, without
redirects, to one of three fixed addresses. All pages are read and checked before one step books, for each day and project, what is different from the last
time (`provider_cost_snapshots`), as money spent or given back.

**Decisions.**
- **PC-a** Only owners and admins of the company and of the server import, and no key with limits. As in TS, but for the last.
- **PC-b** A secret that is turned off, personal or removed is answered as one that is not there (403), without telling which.
- **PC-c** At most a million dollars for one project on one day. TS takes more.
- **PC-d** The import is told in the feed under the name of who asked. TS tells only each event.
- **PC-e** By hand nobody can book under the keys of these events, as a later correction could not be booked then.
- **PC-f** Bad requests and bad reports are 422. What a secret is for has at most 4096 characters.

**Checks.** Tests in `services/provider_costs.rs` and `routes_provider_costs.rs`. Nothing was asked of a real provider: that needs an admin key.
