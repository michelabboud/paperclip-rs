# P113 · What the first steps of a new person tell

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p113-onboarding-events`, from P112

**What it is.** `POST /api/onboarding/telemetry` (TS `routes/onboarding-telemetry.ts`). The browser tells how somebody gets on with the first steps: 17 kinds of events with fields that are checked one by one.

**How.** `routes_onboarding_telemetry.rs`: a table of the events and their fields, at most 120 events of one person in a minute. Nothing is kept and no migration is needed.

**Threats.**
- Free text or a secret gets in: only flags, numbers, ids, times, short names and fixed words are taken, and a field that is not known is refused.
- Somebody tells of a company that is not theirs: 404. Agents get 403.
- Somebody floods it: the limit, for at most 2000 people at once.

**Decisions.**
- **QC-a** The original sends the events to PostHog only in Paperclip Cloud. There is no such sender here, so the answer always has `X-Paperclip-Telemetry-Delivered: 0`, as the original's own does on a server of one's own. The browser then decides by itself.
- **QC-b** (differs from TS) Who asks is looked at before what they ask, and a company that one may not see is not found (404, not 403), as everywhere in this server.

**Checks.** `routes_onboarding_telemetry::tests`.
