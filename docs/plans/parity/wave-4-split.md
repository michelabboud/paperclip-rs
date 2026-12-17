# Wave 4 split: automation and oversight, 122 routes in 37 plans

Written 2026-12-15 against checkpoint 0.1.52, from section 4 of
[the route gap report](../../reports/2026-12-14-route-gap.md). Every route of that section is in exactly one plan below.
Addresses are the original’s, under `/api`.

**Builder.** *Small* means `muse-ember-1.1` builds from the linked brief. The route reads data or writes local records
under an existing access rule or a prerequisite’s shared guard. *Strong* means a strong model builds the route
because it starts, stops, provisions or runs an agent, calls a model or outside service, touches files or secrets,
or establishes an access rule. The strong rows name the behavior and the data they own.

**Order.** The “First” column names the prerequisites. The coordinator assigns migration numbers and serializes
edits to shared registries. Start the next ready plan when its prerequisites are accepted.

| Plan | Title | Routes | Builder | First |
|---|---|---|---|---|
| [W4-01](w4-01-primary-agent.md) | Personal primary agent | 2 | small | P03 |
| [W4-02](w4-02-inbox-agent-policy.md) | Read personal inbox agent policy | 2 | small | W4-37 |
| [W4-03](w4-03-workflows.md) | Read case workflow templates | 2 | small | W4-36 |
| [W4-04](w4-04-remote-agent-profiles.md) | Remote agent profile metadata | 2 | small | none |
| [W4-05](w4-05-attention-run-history.md) | Attention run history | 1 | small | W2-42 |
| [W4-06](w4-06-setup-progress-read.md) | Read a setup checklist | 1 | small | W4-24 |
| [W4-07](w4-07-managed-agent-profile-list.md) | Managed agent profile list | 1 | small | W4-31 |
| [W4-08](w4-08-responsibility-runs.md) | Recent runs under a responsibility | 1 | small | W4-30 |
| [W4-09](w4-09-responsibility-status-report-reads.md) | Read responsibility status reports | 2 | small | W4-27 |
| [W4-10](w4-10-summary-slot-reads.md) | Read summary slots and revisions | 2 | small | W4-28 |
| [W4-11](w4-11-status-card-reads.md) | Read status cards | 2 | small | W4-16 |
| [W4-12](w4-12-status-card-history.md) | Status-card update and revision history | 2 | small | W4-16 |
| [W4-13](w4-13-attention-badge-and-task-index.md) | Attention badge and task index | 2 | small | W4-17 |
| W4-14 | Decision queues, items and triage | 9 | strong | W2-17, W2-42 |
| W4-15 | Decision retention and shelf | 3 | strong | W4-14 |
| W4-16 | Status-card lifecycle, query execution and write-back | 8 | strong | W2-02, W2-17, W4-19 |
| W4-17 | Attention feed and decision history | 2 | strong | P01, W4-14, W4-15, W4-20 |
| W4-18 | Claim, close and transfer attention | 3 | strong | W4-17 |
| W4-19 | Built-in agent bundles and routine controls | 8 | strong | P16, W4-01 |
| W4-20 | Decision training snapshots and export | 7 | strong | W2-17, W3-14 |
| W4-21 | Responsibility automation conversations, proposals and check reports | 7 | strong | W4-29, W4-30 |
| W4-22 | Responsibility dashboard, conversations and versions | 7 | strong | W4-30 |
| W4-23 | Fast-response settings, availability, model picker, test and history | 6 | strong | W5-20 |
| W4-24 | Setup checklist handoff and token-authenticated updates | 4 | strong | W3-06, W3-11 |
| W4-25 | Decision-model settings, availability, test and history | 5 | strong | W5-20 |
| W4-26 | Responsibility bar conversations and proposals | 5 | strong | W4-30, W4-35 |
| W4-27 | Write or request responsibility status reports | 2 | strong | W4-30 |
| W4-28 | Generate and write summary slots | 2 | strong | W4-19, W2-17, W2-40, P12 |
| W4-29 | Routine suggestions and repeat as routine | 4 | strong | P10 |
| W4-30 | File, unfile and delegate responsibility work | 3 | strong | run identity step 1, W2-17 |
| W4-31 | Managed agent profile write | 1 | strong | W2-34 |
| W4-32 | Generated responsibility summaries | 2 | strong | W4-25, W4-30, W4-35 |
| W4-33 | Onboarding chat and greeting | 2 | strong | W4-34 |
| W4-34 | Apply the onboarding seed | 1 | strong | none |
| W4-35 | Responsibility metrics and readings | 5 | strong | W4-30 |
| W4-36 | Create and edit case workflow templates | 2 | strong | run identity step 1 |
| W4-37 | Set inbox agent policy and enforce consent | 2 | strong | run identity step 1, W2-03 |

Total 122. Small: 13 plans, 22 routes. Strong: 24 plans, 100 routes.

## Data this port does not record yet

- **Personal automation choices** (W4-01, W4-37). Primary-agent preference and initialization state, and inbox
  agent policy, need their own per-company/person records. W4-01 builds after P03’s personal agent membership rows.
  W4-37 records explicit agent inbox consent and enforces it where agents ask to read or manage a person's inbox.
- **Case workflows** (W4-36). The port stores cases and their documents. W4-36 supplies a company-scoped template
  table and run write gate. W4-03 reads its metadata and content snapshots.
- **Provider profiles and setup checks** (W4-04, W4-24, W4-31). Add profile revisions and qualification metadata,
  and separately record expiring setup progress and its token hash. A checklist read only needs its public fields.
- **Attention, decisions and training** (W4-14, W4-15, W4-17, W4-18, W4-20). Existing approval, decision, task,
  interaction and heartbeat rows supply sources. Queues, triage, shelf versions, audience changes and redacted
  training snapshots need durable producers. Recovery outcome evidence comes from W2-42.
- **Status and summaries** (W4-16, W4-19, W4-28). Status cards, update ledgers, summary slots and built-in bundle
  resource bindings are missing. Documents and revisions exist. Generation creates the scope binding, task/run
  attribution, and saved output. A history route reads those records after the writer lands.
- **Responsibility automation** (W4-21, W4-22, W4-26, W4-27, W4-30, W4-35). Responsibility rows, links,
  bars and basic routines exist. Add directed-owner scope, the conversation/proposal links, dashboard versions,
  standing-check results and status-report state, and supporting metrics and reading history. W4-30 owns shared
  membership selection over tasks and routines. W4-08 can then join those to existing run rows.
- **Provider admission and history** (W4-23, W4-25, W4-32). Fast-response and decision-model settings and
  invocation rows need credential grant checks, billing outcomes and safe task linkage before their reads work.
- **Onboarding** (W4-33, W4-34). The chat stores greeting state on the person/agent conversation. The seed needs a
  durable applied revision and the resulting agent and goal ids so cloud retries converge on one result.

## The plans

**W4-01 Personal primary agent.** Read and set the caller’s preference, join the chosen agent, and maintain the
sticky initialization bit when an agent is first hired, left, or terminated. The preference and join are local
writes. [Brief](w4-01-primary-agent.md). `GET /companies/:companyId/primary-agent/me`,
`PUT /companies/:companyId/primary-agent/me`.

**W4-02 Read personal inbox agent policy.** Show the person’s saved mode and allowlist, or the default before a
save. Other-person reads reuse the existing `users:manage_permissions` gate. [Brief](w4-02-inbox-agent-policy.md).
`GET /companies/:companyId/users/me/inbox-agent-policy`,
`GET /companies/:companyId/users/:userId/inbox-agent-policy`.

**W4-03 Read case workflow templates.** List templates and read local template text with its content snapshot
under company access. [Brief](w4-03-workflows.md). `GET /companies/:companyId/workflows`, `GET /workflows/:id`.

**W4-04 Remote agent profile metadata.** Read and upsert AgentCore configuration and local qualification metadata.
The handler uses board/company access and rejects credential material. Provisioning, role assumption and any
provider invocation belong to the runner. [Brief](w4-04-remote-agent-profiles.md).
`GET /companies/:companyId/remote-agent-profiles`, `POST /companies/:companyId/remote-agent-profiles`.

**W4-05 Attention run history.** Read the company’s failure and recovery timeline after applying the existing
board task-visibility filter. Return fixed diagnostic labels and task metadata, with no provider call.
[Brief](w4-05-attention-run-history.md). `GET /companies/:companyId/attention/run-history`.

**W4-06 Read a setup checklist.** Show checklist progress to its creator or an already privileged board caller
after the company check. Read the fields of the public checklist projection and leave token handling to W4-24.
[Brief](w4-06-setup-progress-read.md). `GET /agent-setup-progress/:id`.

**W4-07 Managed agent profile list.** Read stored board-visible profile metadata, including the opaque company
secret reference id. The list performs no secret lookup or resolution.
[Brief](w4-07-managed-agent-profile-list.md). `GET /companies/:companyId/managed-agent-profiles`.

**W4-08 Recent runs under a responsibility.** Read existing heartbeat records on the readable work selected by the
shared responsibility scope, including tasks created by filed routines. [Brief](w4-08-responsibility-runs.md).
`GET /responsibilities/:id/runs`.

**W4-09 Read responsibility status reports.** Read recent reports, chosen reporters and pending request state
through the owner scope and report storage supplied by the preceding strong work.
[Brief](w4-09-responsibility-status-report-reads.md). `GET /companies/:companyId/responsibilities/status-reports`,
`GET /responsibilities/:id/status-report`.

**W4-10 Read summary slots and revisions.** Read the current document, active generation reference and newest
revisions for a scope. W4-28 supplies the selector and visibility check shared with generation, including derived
text and workspace scope. [Brief](w4-10-summary-slot-reads.md).
`GET /companies/:companyId/summary-slots/:scopeKind/:slotKey`,
`GET /companies/:companyId/summary-slots/:scopeKind/:slotKey/revisions`.

**W4-11 Read status cards.** List active or archived cards and read one card with its visible watched count,
summary and daily usage. Reuse the card projection and title/body visibility supplied by the strong status-card
work. [Brief](w4-11-status-card-reads.md). `GET /companies/:companyId/status-cards`, `GET /status-cards/:id`.

**W4-12 Status-card update and revision history.** Read saved update and document revision projections, using the
history visibility check and data producer from the strong status-card work.
[Brief](w4-12-status-card-history.md). `GET /status-cards/:id/summary-revisions`, `GET /status-cards/:id/updates`.

**W4-13 Attention badge and task index.** Read the already-scoped counts and task ids through the shared feed
service. The two routes return compact projections with the same personal routing and privacy rules as the feed.
[Brief](w4-13-attention-badge-and-task-index.md). `GET /companies/:companyId/attention/summary`,
`GET /companies/:companyId/attention/tasks`.

**W4-14 Decision queues, items and triage.** Strong for the new queue and triage grants, ownership, and visibility
of heterogeneous sources. Supply a common source-read check for retention. Persist seeded queues, memberships,
triage state and activity. `DELETE /companies/:companyId/decision-queues/:key/items/:sourceKind/:sourceId`,
`GET /companies/:companyId/decision-queue-seed-rules`, `GET /companies/:companyId/decision-queues`,
`GET /companies/:companyId/decision-queues/:key/items`,
`GET /companies/:companyId/decision-triage/:sourceKind/:sourceId`,
`PATCH /companies/:companyId/decision-queues/:key`, `POST /companies/:companyId/decision-queues`,
`POST /companies/:companyId/decision-queues/:key/items`,
`PUT /companies/:companyId/decision-triage/:sourceKind/:sourceId`.

**W4-15 Decision retention and shelf.** Strong for source authority and archive lifecycle. Keep, archive and
revive use the same readable source boundary as queues. Persist versioned shelf state and leave notification
delivery behind the existing authorization boundary.
`PATCH /companies/:companyId/decision-retention/:sourceKind/:sourceId`,
`POST /companies/:companyId/decision-retention/:sourceKind/:sourceId/archive`,
`POST /companies/:companyId/decision-retention/:sourceKind/:sourceId/revive`.

**W4-16 Status-card lifecycle, query execution and write-back.** Strong because create and edit can enqueue
generation, dry-run exposes task queries, delete checks author authority, and write-back authenticates the exact
generation task and run. Record card state and per-update/revision source provenance. Supply the experimental
switch and scoped projections for W4-11 and W4-12. `DELETE /status-cards/:id`, `GET /status-cards/:id/dry-run`,
`PATCH /status-cards/:id`, `POST /companies/:companyId/status-cards`, `POST /status-cards/:id/recompile`,
`POST /status-cards/:id/refresh`, `PUT /status-cards/:id/query`, `PUT /status-cards/:id/summary`.

**W4-17 Attention feed and decision history.** Strong for personal audience, resolver and source visibility,
retention materialization and private receipts. Supply the same scoped count and task projections for W4-13.
History reads historical outcomes with the source checks applied before paging or aggregation.
`GET /companies/:companyId/attention`, `GET /companies/:companyId/attention/history`.

**W4-18 Claim, close and transfer attention.** Strong for claim and transfer authority and for close paths that
withdraw an interaction, cancel an approval or decision and can notify or wake an agent. Keep personal hides
separate from source state. `POST /companies/:companyId/attention/:sourceKind/:sourceId/claim`,
`POST /companies/:companyId/attention/:sourceKind/:sourceId/close`,
`POST /companies/:companyId/attention/:sourceKind/:sourceId/transfer`.

**W4-19 Built-in agent bundles and routine controls.** Strong for reconcile, provision, reset, resume and run,
schedules and grants, and materialized instruction and skill files. List and status inspect file-backed resource
drift and project redacted bundle state. Provisioning preserves creator attribution while skipping personal
primary-agent initialization. `GET /companies/:companyId/built-in-agents`,
`GET /companies/:companyId/built-in-agents/:key/status`,
`POST /companies/:companyId/built-in-agents/:key/provision`,
`POST /companies/:companyId/built-in-agents/:key/reconcile`,
`POST /companies/:companyId/built-in-agents/:key/reset`,
`POST /companies/:companyId/built-in-agents/:key/routines/:routineKey/disable`,
`POST /companies/:companyId/built-in-agents/:key/routines/:routineKey/enable`,
`POST /companies/:companyId/built-in-agents/:key/routines/:routineKey/run`.

**W4-20 Decision training snapshots and export.** Strong for author-only changes and for capturing, retaining and
exporting task, comment and run data against source visibility and content-deletion rules. Preview assembles a
local snapshot and applies the same capture privacy rules. `DELETE /decision-training/:id`,
`GET /companies/:companyId/decision-training`, `GET /companies/:companyId/decision-training/export.jsonl`,
`GET /decision-training/:id`, `PATCH /decision-training/:id`, `POST /companies/:companyId/decision-training`,
`POST /companies/:companyId/decision-training/preview`.

**W4-21 Responsibility automation conversations, proposals and check reports.** Strong for the directed-owner
overview, conversation task and wakeup, offer acceptance that can return a webhook secret, and the assigned-agent
standing-check write rule. Own heartbeat standing-check trigger/result recording and agent guidance.
`GET /companies/:companyId/responsibilities/automation`, `GET /issues/:id/automation-conversation`,
`POST /issues/:id/automation-conversation`, `POST /issues/:id/automation-proposals`,
`POST /issues/:id/automation-proposals/:interactionId/accept`,
`POST /issues/:id/automation-proposals/:interactionId/decline`, `POST /routines/:id/standing-check-results`.

**W4-22 Responsibility dashboard, conversations and versions.** Strong for directed-owner access, starting an
agent conversation and accepting or restoring a cross-record change set. Version listing can create a checkpoint
for a writer, so keep it with the snapshot producer. `GET /companies/:companyId/responsibility-dashboard`,
`GET /companies/:companyId/responsibility-dashboard/versions`,
`POST /companies/:companyId/responsibility-dashboard/conversation`, `POST /issues/:id/dashboard-changes`,
`POST /issues/:id/dashboard-changes/:interactionId/accept`,
`POST /issues/:id/dashboard-changes/:interactionId/decline`,
`POST /responsibility-dashboard-versions/:id/restore`.

**W4-23 Fast-response settings, availability, model picker, test and history.** Strong for cloud/operator and
connection authority, metered public/private invocation history, and credential-aware admission. The model list
can fetch the OpenRouter catalog and the test calls a provider. Availability checks admission.
`GET /companies/:companyId/fast-response`, `GET /companies/:companyId/fast-response/availability`,
`GET /companies/:companyId/fast-response/history`, `GET /companies/:companyId/fast-response/models`,
`POST /companies/:companyId/fast-response/test`, `PUT /companies/:companyId/fast-response`.

**W4-24 Setup checklist handoff and token-authenticated updates.** Strong for creating a short-lived bearer
credential and authorizing checklist, item and finish writes by an outside setup agent. Record checklist ownership
and expose the safe public projection for W4-06. `POST /agent-setup-progress/:id/finish`,
`POST /agent-setup-progress/:id/items/:key`, `POST /companies/:companyId/agent-setup-progress`,
`PUT /agent-setup-progress/:id/checklist`.

**W4-25 Decision-model settings, availability, test and history.** Strong for scoped provider grants, metered and
task-filtered history, and the test that runs the decision provider. Availability resolves admission without
running inference. `GET /companies/:companyId/decision-model`,
`GET /companies/:companyId/decision-model/availability`, `GET /companies/:companyId/decision-model/history`,
`POST /companies/:companyId/decision-model/test`, `PUT /companies/:companyId/decision-model`.

**W4-26 Responsibility bar conversations and proposals.** Strong for creating and waking an agent conversation,
directed-owner and agent proposal authority, and applying a bar plus chosen companion metrics.
`GET /responsibilities/:id/bar-conversation`, `POST /issues/:id/bar-proposals`,
`POST /issues/:id/bar-proposals/:interactionId/accept`, `POST /issues/:id/bar-proposals/:interactionId/decline`,
`POST /responsibilities/:id/bar-conversation`.

**W4-27 Write or request responsibility status reports.** Strong for deciding which agent may report and for the
request that creates and wakes a private task. Own report storage, reporter selection, pending-request lookup and
the shared status projections for W4-09. `POST /responsibilities/:id/status-report`,
`POST /responsibilities/:id/status-report/request`.

**W4-28 Generate and write summary slots.** Strong for creating and waking the Summarizer and authenticating its
write-back against the assigned task and live run. Own the experimental switch, slot/document linkage and the
visibility check for scope-derived summaries and revisions.
`POST /companies/:companyId/summary-slots/:scopeKind/:slotKey/generate`,
`PUT /companies/:companyId/summary-slots/:scopeKind/:slotKey`.

**W4-29 Routine suggestions and repeat as routine.** Strong for assigned-agent offer authority and the
private-to-company publication check when converting a task into scheduled work. Keep the source-lineage,
private-task, duplicate-offer and accept-claim rules together. `POST /issues/:id/repeat-as-routine`,
`POST /issues/:id/routine-suggestions`, `POST /issues/:id/routine-suggestions/:interactionId/accept`,
`POST /issues/:id/routine-suggestions/:interactionId/decline`.

**W4-30 File, unfile and delegate responsibility work.** Strong for owner and acting-agent authority on both sides
of a move and for delegation that creates an assigned task and wakes the agent. Own the shared directed-owner read
gate and scoped member task/routine selection used by the other responsibility plans.
`POST /responsibilities/:id/delegate`, `POST /responsibilities/:id/file`, `POST /responsibilities/:id/unfile`.

**W4-31 Managed agent profile write.** Strong for binding an executable profile to a live company-scoped API-key
secret reference and validating immutable qualification. Own the profile store and list-row contract for W4-07.
`POST /companies/:companyId/managed-agent-profiles`.

**W4-32 Generated responsibility summaries.** Strong despite GET: a missing or stale responsibility summary can
trigger background model generation. Filter facts through the directed-owner work scope before generation and
cache results within that scope. `GET /companies/:companyId/responsibilities/summary`,
`GET /responsibilities/:id/summary`.

**W4-33 Onboarding chat and greeting.** Strong for private chat and greeting. The onboarding handler finds or
creates the personal conversation using seed context. The greeting adds fixed welcome text and a human-only choice
whose resolution can wake the assignee. `POST /companies/:companyId/chats/:agentRef/onboarding`,
`POST /companies/:companyId/chats/:agentRef/onboarding/greeting`.

**W4-34 Apply the onboarding seed.** Strong for the trusted cloud-to-company boundary and revisioned provisioning
or update of the initial agent and goal. The handler applies supplied seed content to an existing company.
`POST /companies/:companyId/onboarding-seed`.

**W4-35 Responsibility metrics and readings.** Strong for owner/admin configuration and working-agent reading
authority, including which agents can write now, backdate or correct a reading. Record supporting metric
definitions and historical readings, including changes to the primary bar.
`DELETE /responsibilities/:id/metrics/:metricId`, `GET /responsibilities/:id/metrics`,
`PATCH /responsibilities/:id/metrics/:metricId`, `POST /responsibilities/:id/metrics/:metricId/readings`,
`PUT /responsibilities/:id/metrics`.

**W4-36 Create and edit case workflow templates.** Strong for the case-creation trust rule and the transactional
write fence that binds mutations to a still-authorized agent run and task. Own the workflow table and activity
writer for W4-03. `POST /companies/:companyId/workflows`, `PATCH /workflows/:id`.

**W4-37 Set inbox agent policy and enforce consent.** Strong because saving a policy changes which agents can
access a person's inbox. Preserve the distinction between an implicit default and an explicit open grant, validate
company agent ids, and apply the active-user and scoped-grant rules in the admission check. Own the table and
writes for W4-02. `PUT /companies/:companyId/users/me/inbox-agent-policy`,
`PUT /companies/:companyId/users/:userId/inbox-agent-policy`.
