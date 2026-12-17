# W2-02 · Company search and extraction

Dev mode: production.
Builder: strong — apply actor-specific issue and source visibility to search, extraction and counts.
For the builder, read `docs/guides/small-model-lanes.md` first. Size is 2 GET routes, 0 tables, 1 new file.
This lane has no prerequisite. The coordinator accepts the evidence and starts the next authorized task at close-out.

**Threat sketch.** The caller controls search terms, filters and paging. A result, count, excerpt, link or facet can
expose a private row. Apply company, task and project gates before counting or extracting. Bind SQL values and compare
user terms literally. Apply Rust's credential sanitization before matching text. Never resolve or fetch a matched link.

**Goal.** Search company tasks, comments, documents, artifacts, agents and projects. Extract literal or URL occurrences
from readable tasks and their text sources. Both routes use the same actor budget.

**Copy from** `crates/paperclip-server/src/routes_access.rs` for JSON errors, `consume_token_limit` and memory tests.

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_company_search.rs` | New handlers, narrow store readers, search/extract logic and inline tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and two catalog entries in step 5 |

## Step 1 · Access and query validation

Use `State<AppState>`, `Actor`, `Path<String>` and `RawQuery`. Check signed in, parse the company UUID, call
`require_company` and fetch `Store::get_company`. GET extraction leaves a viewer's `read_only_companies` empty.
Treat invalid, missing and unauthorized companies alike. Use `ApiError` except for the richer rate-limit response.

For an agent resolve its company policy before validation. Load its `get_agent_permissions` and, if the authenticated
actor has a run ID, `get_run` plus the JSON object `executionPolicy` from `get_run_context_snapshot`. Require run
company and agent to match the actor. Feed these to `trust_preset::resolve_core_trust_preset` as agent and run
`PolicySource` values in `ResolveCoreInput` with the other sources `None`. Allow only `Standard`; deny invalid
bindings, `Denied` and `LowTrustReview` with the search boundary error. Use the existing services
`crates/paperclip-server/src/services/trust_preset.rs` and `authorization.rs`. For the company-level decision, call
`Store::load_authorization_inputs` with no project ID, then `decide(http_actor, DecideAction::ProjectRead,
DecideResource::Company { company_id }, inputs)`. Use principal `user` or `agent` and the authenticated ID.
Pass the agent's trimmed responsible user if nonblank and different from `local-board`. For the local board use
the existing local-implicit allow. If the decision is denied use the search boundary error.

| Caller | Both routes |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 200 after scope and row checks. Low trust or denied scope gets 403 `Company search is outside this actor's authorization boundary` |
| Agent of another company | 404 `resource not found` |
| Viewer | 200 after row checks |
| Member | Same as viewer |
| Administrator | Same as member, with effective instance-admin checks from existing readers |
| Local board | 200. `me` means `local-board` |

Malformed/unknown company also gives 404 `resource not found`. Other extractor errors keep their existing bodies.
Read failures return 500 `internal server error`. Search with `assigneeUserId=me` by an agent is 403
`assigneeUserId=me requires board authentication`. For board resolve it with `routes_issues::board_user_id`;
otherwise treat the supplied user ID as a literal assignee filter on readable issues.

Decode query pairs with `reqwest::Url`, a constant dummy origin, `set_query` and `query_pairs`. Keep all flat repeat
values for lists; for a scalar take the first. Ignore unknown keys, including extract's unsupported filters.
Treat a bracketed known field such as `q[x]` as a malformed field (400 `<field> must be a string`, or the corresponding
list/integer error). An empty optional string is absent after trim. For integers an empty raw string defaults,
otherwise trim, accept only optional minus plus ASCII decimal digits, then range check. Exact messages are
`<field> must be an integer` and `<field> must be between <min> and <max>`. All query errors are 400 with `{"error":"…"}`.
Validate in the order in each list here.

**Search query**

- `q` defaults to empty; trim and take the first 200 UTF-16 code units without splitting a scalar.
- `scope` defaults to `all`; allow `all,issues,comments,documents,artifacts,agents,projects`. Error
  `scope must be a supported search scope`.
- `limit` default 20, range 1–50. `offset` default 0, range 0–200.
- `status`, `displayStatus`, `priority` accept repeated comma lists, trim, drop empty entries and deduplicate.
  Statuses are `backlog,todo,in_progress,in_review,done,blocked,cancelled`; display also accepts `monitoring`.
  Priorities are `critical,high,medium,low`. Errors `<field> must be a comma-separated string` for wrong shape and
  `<field> contains an unsupported value` for a bad item.
- `assigneeAgentId` is absent, a hyphenated UUID or case-insensitive `null` (unassigned). Error
  `assigneeAgentId must be a UUID or 'null'`. `assigneeUserId` is arbitrary trimmed text. `projectId` and `labelId`
  take hyphenated UUIDs or absence; error `<field> must be a UUID`. A present label filter matches zero Rust issues.
- `updatedWithin` allows 1–999 with no leading zero and suffix `h,d,w,m` (month is 30 days). Error
  `updatedWithin must be a duration like 24h, 7d, 4w, or 3m`. `updatedAfter` is an RFC 3339 timestamp or
  `YYYY-MM-DD` at UTC midnight, parsed with `time`. Error `updatedAfter must be a valid date`.
  Both filters are inclusive and may coexist on search. Sample `paperclip_domain::now()` once per request.
- `sort` defaults to `relevance`. Other values are `updated,created,priority`. Error
  `sort must be relevance, updated, created, or priority`.

**Extract query**

- Require `contains`, trimmed length 2–200 UTF-16 units. Errors `contains must be at least 2 characters` or
  `contains must be at most 200 characters`.
- `kind` defaults to `literal`, also accepts `url`. Error `kind must be literal or url`.
  `scope` defaults to `all`, also accepts `issues,comments,documents`. Error
  `scope must be all, issues, comments, or documents`.
- `limit` default 100, range 1–200; `offset` default 0, range 0–5000; `matchesPerIssue` default 20, range 1–200.
- Apply `status`, `updatedWithin` and `updatedAfter` as above. If both date filters are supplied, return
  `updatedWithin and updatedAfter cannot be used together`.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 2 · Share the rate limit

Copy the mutex and `VecDeque<Instant>` sliding-window approach. Add
`fn consume_search_limit(buckets: &mut HashMap<(Uuid, bool, String), VecDeque<Instant>>, key: (Uuid, bool, String), now: Instant) -> SearchAdmission`.
The boolean distinguishes agent and board. Key by company and authenticated agent UUID or `board_user_id`; one
bucket for both paths, no IP/client-provided key. Keep 60 hits in 60 seconds, expiring hits with age at least 60
seconds. Sweep expired buckets as calls arrive. Order the locks so the guard is dropped before DB work or `.await`.
`SearchAdmission` carries `remaining: usize` and `retry_after_seconds: Option<u64>`.
After validation, consume one hit before reading result sources. Include `X-RateLimit-Limit: 60` and
`X-RateLimit-Remaining` on successful reads and refusals. At capacity, return 429 with
`Retry-After` (ceiling of time until the oldest hit expires, minimum 1), and
`{"error":"Search rate limit exceeded","retryAfterSeconds":<seconds>}`. Refusals don't add a hit.
Set `Cache-Control: private, no-store` on successful reads. Map a poisoned lock to the generic internal error.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 3 · Company-scoped sources

Add these private helpers to the new module. Use `Store::pool()`, explicit columns and `sqlx::Row::try_get`.
Use bound `?` parameters and chunks of at most 200 IDs. Use existing domain and store types from
`crates/paperclip-domain/src/lib.rs` and `crates/paperclip-db/src/lib.rs`; `SearchIssue`, `SearchSources`,
`SearchAgent` and `SearchProject` are new local row types.

```rust
async fn read_search_issues(store: &Store, cid: Uuid, after_id: Option<Uuid>)
    -> StoreResult<Vec<SearchIssue>>;
async fn readable_search_issues(state: &AppState, actor: &Actor, cid: Uuid, rows: &[SearchIssue])
    -> Result<BTreeSet<Uuid>, ApiError>;
async fn read_search_sources(store: &Store, cid: Uuid, allowed: &[Uuid])
    -> StoreResult<BTreeMap<Uuid, SearchSources>>;
async fn read_search_agents(store: &Store, cid: Uuid, after_id: Option<Uuid>)
    -> StoreResult<Vec<SearchAgent>>;
async fn read_search_projects(store: &Store, cid: Uuid, after_id: Option<Uuid>)
    -> StoreResult<Vec<SearchProject>>;
async fn read_search_signals(store: &Store, cid: Uuid, issue_ids: &[Uuid])
    -> StoreResult<BTreeMap<Uuid, SearchSignals>>;
```

- Read `issues` where `company_id = ? AND hidden_at IS NULL` ordered by `id ASC`, 200 at a time with an exclusive
  ID cursor. Select `id,identifier,title,description,status,priority,assignee_agent_id,assignee_user_id,project_id,
  visibility,conversation_agent_id,conversation_user_id,origin_kind,origin_id,responsible_user_id,execution_run_id,
  created_at,updated_at`. Parse times as RFC 3339.
- For board, combine `routes_tree_control::tree_board_actor` and `Store::readable_tree_issues`. For an agent,
  authorize its linked projects with `services::skill_access::readable_project_ids`. Private issues require its own
  assignment; also intersect all issues with the responsible person's `readable_tree_issues` using
  `TreeControlActor { user_id, instance_admin: false }` when delegated. For a personal conversation require the
  board user to own it, or the agent to be `conversation_agent_id`. For `responsibility_dashboard` the owner is
  `origin_id`; for `responsibility_bar,responsibility_status_update,automation_conversation,onboarding_chat` it is
  `responsible_user_id`. Those origins require the matching board owner or assigned agent (and matching delegated
  user when set). Rejected rows contribute to no result, artifact, facet, count or page boundary.
- Only for approved issue IDs, load non-deleted `issue_comments` (`id, issue_id, body, source_trust, created_at`)
  ascending by `created_at,id`, and `issue_documents` joined to `documents` (`issue_id,key,document_id,title,latest_body,
  source_trust,created_by_agent_id,updated_by_agent_id,updated_at`), ascending by key and document ID. Use joins
  constrained by company even when IDs are unique. Skip all quarantined comment/document sources for agents,
  via `is_low_trust_quarantined`; if stored source-trust JSON is malformed, skip that source. Use
  `paperclip_domain::redaction::redact_text` on every content string before matching and projection.
- Enrich approved issues with `displayStatus` via same-company live runs and pending interactions. For
  agent-assigned `in_progress` with no user assignee use `in_progress` if queued/running, else `in_review` if pending,
  else `todo`; other statuses pass through. For `externalConversationState`, choose latest same-company
  `chat_conversations` by `created_at DESC,id DESC`, joined to active/verifying `chat_endpoints` for the assigned
  agent. A Slack/Speko row in active/waiting gives its state (Speko also requires matching endpoint ID and
  `origin_id`). Waiting changes to active if not in review, has an execution run, live run or pending interaction.
  No match gives null. A blocked result uses a glyph built from readable
  `issue_relations` edges (`type='blocks'`, blocker at `issue_id`) and same-company run state. Use only visible
  non-done direct blockers. Cover an open blocker with a human assignee, pending interaction or queued/running
  work on it or a readable direct child. Remaining `in_review` blockers stall, the rest need attention.
  Choose hard attention, stalled, then covered. Count each direct edge once.
  With no visible blockers, a live root is covered and otherwise needs attention.
  Glyph keys are `state,reason,unresolvedBlockerCount,coveredBlockerCount,stalledBlockerCount,attentionBlockerCount,
  sampleBlockerIdentifier,sampleStalledBlockerIdentifier`. Use `needs_attention/attention_required`,
  `stalled/stalled_review` or `covered/active_child` (all covered blockers are children), `covered/active_dependency`
  (another dependency), or null reason for a live root with no blockers; sample fields both null. Nonblocked glyph is null.
- For agent search project `id,name,capabilities,role,created_at,updated_at` from `agents`. For project search project
  `id,name,description,created_at,updated_at` from unarchived `projects` and call `readable_project_ids` for both actor
  types. Both branches page like issues. Read only allowed non-task display fields, including no agent config.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 · Match, aggregate and render

**Search.** Normalize `q` by collapsing whitespace and lowercasing. Tokenize nonempty double-quoted phrases or
unquoted nonspace terms. Drop unquoted `a,an,the,and,of,to,for,in,on,with` unless this leaves no tokens. Deduplicate
in input order and take up to eight. A nonempty normalized query with no tokens has no matches. The empty query
matches issues only when an issue filter is active and scope is `all` or `issues`. Normalize typeable identifiers
`PAP-42`, `PAP 42` and `PAP42` to `pap-42` for exact/prefix matching. Terms of 1–3 letters must start a word
(preceding character absent or non-alphanumeric); others are literal substrings including `%`, `_` and `\`.

Combine term hits across issue fields for the issue branch, across same-issue comments for the comment branch, and
across same-issue document titles/bodies for the document branch. `all` may combine across these three channels.
`issues` requires direct coverage or identifier match. `comments`/`documents` require a hit in their requested channel
and full combined coverage or an identifier hit. Emit one issue result per task. Apply issue filters using AND
across fields and OR within a list, regardless of sort or page. Suppress agent/project results while any issue filter
is active. In their scopes, any token or the phrase across public fields matches. For artifacts use agent-created/updated documents
except keys `continuation-summary` and `pipeline-case-body`. Require the normalized token phrase in document title,
body, parent identifier or task title. Apply the issue filters and privacy. Title is document title or key,
ID is `document:<documentId>`, `source=document`, `mediaKind=document`, and its link anchors to the document key.

Rank issues by first available band: exact ID 8000, ID prefix 7000, exact title 6000, phrase in title with all title
terms 5000, all title terms 4000, all direct issue terms 3000, all thread terms 2000, conservative typo fallback
1000. Fallback requires scope `all`/`issues`, no literal issue matches under the current filters, one unquoted
term of length at least 5 and a title word within one character insertion, deletion, substitution or adjacent
transposition. Accumulate literal and fallback counts/paging separately and choose the fallback only if needed.
Add ten per whole title term, 30 if title
begins with the token phrase, ten if nonterminal. No-text filter browse scores 0. Other types score ten times
(90 for normalized query in concatenated public text, 20 per contained token, 80 for title prefix).
Merge globally. Relevance sorts score DESC, updated DESC; updated sorts updated DESC, score DESC; created sorts
created DESC, updated DESC; priority sorts critical/high/medium/low/other, updated DESC, score DESC. Every sort
ends in ID DESC. For artifacts use updated as created. While scanning batches, keep only the best `offset+limit+1`
rows (a bounded sorted vector is enough), and accumulate exact counts over authorized matches. Slice at offset;
`hasMore` uses the extra row.

`countsByType` always has keys `issue,comment,document,artifact,agent,project` with numeric counts. Within the requested
scope, count matching tasks by branch once per task and non-task rows once per result. A merged issue can appear
in multiple type counts. `filterOptionCounts` always has object keys `status,displayStatus,priority,assigneeAgentId,
assigneeUserId,projectId,labelId,updatedWithin`. Omit each facet's own filter when calculating it (`status` and
`displayStatus` omit both together); preserve other filters, actor and requested issue scope. For a non-issue scope
use `all` issue matching for facets. Exclude null assignee/project keys. Compute `24h,7d,30d,90d` with both time
filters removed; `labelId` is `{}`. When there are zero matches before paging and issue filters are active, return
`zeroResults: {"unfilteredTotal","loosenSuggestions"}` with total after dropping all issue filters and one
`{"filter","values","resultCount","additionalCount"}` entry per active filter with that filter alone dropped.
Drop both status lists together; sort suggestions by additional count descending with validation-order ties.
Otherwise `zeroResults` is null. A blank query with no filters returns empty counts/facets and no suggestions.

**Search response.** `GET /api/companies/{cid}/search` returns 200
`{"query","normalizedQuery","scope","sort","limit","offset","results","countsByType","filterOptionCounts","zeroResults","hasMore"}`.
Every result has `{"id","type","score","title","href","matchedFields","sourceLabel","snippet","snippets","issue","artifact",
"updatedAt","previewImageUrl"}`. Nested `issue` keys are `id,identifier,title,status,displayStatus,externalConversationState,
blockerAttention,priority,assigneeAgentId,assigneeUserId,projectId,updatedAt`. Nested `artifact` keys are
`id,source,mediaKind,issueId,issueIdentifier,issueTitle,projectId,projectName,updatedAt`; fall back to issue ID
for its identifier. Either inapplicable nested value is null. Issue result title is identifier plus space plus title
when identified. Build same-origin paths `/<prefix>/issues/<identifier-or-id>`, `/<prefix>/agents/<id>` and
`/<prefix>/projects/<id>` with encoded segments and prefix fallback `company`. Direct issue hits open the issue.
Thread-only hits append `#comment-<id>` or `#document-<key>`, from the chosen snippet. No previews from arbitrary
Markdown URLs; `previewImageUrl` is null. Use RFC 3339 times and explicit null for missing values.

For issue snippets choose at most two nonempty pieces of matching evidence: identifier, title, description,
comment, document. For context hits move winning context first, choosing comment and document sources by token
coverage and stable source order. Labels are `Identifier`, `Title`, `Description`, `Comment`, and document title
or `Document`. Use `Artifact`, `Agent`, `Project` for non-issue results. `matchedFields` uses field names
(`agent`/`project`/`artifact` on those results). Snippet keys are `field,label,text,highlights`. Strip fenced code
blocks and inline markup, preserve link label, collapse whitespace. Take a window up to 240 UTF-16 units beginning
at most 80 before the first hit; add `...` where cut. Highlights are sorted nonoverlapping UTF-16 `{start,end}` ranges
in the returned text. Map lowercase byte spans back to original character boundaries for both routes before
slicing, including case folds that change byte length. Clip highlight ranges to the window. The first
snippet supplies `snippet` and `sourceLabel`; with no snippet both are null.

**Extract response.** `GET /api/companies/{cid}/search/extract` returns 200
`{"contains","kind","scope","limit","offset","matchesPerIssue","results","hasMore","truncated"}`.
For each allowed, filtered issue, visit title, description, comments in creation order and documents by key with
title before body, using only requested sources. Literal mode emits nonoverlapping case-insensitive hits with their
original casing. URL mode scans tokens beginning `http://`, `https://`, `www.` or a dot-delimited host followed by
a slash (ASCII alphanumeric/hyphen labels, alphabetic suffix at least two letters). Stop at whitespace or
angle brackets, quotes or backtick. Strip trailing `.,;:!?` and unmatched closing parentheses, brackets or braces.
Match `contains` case-insensitively anywhere in the whole URL. Deduplicate whole values case-insensitively per issue,
keep first source and mark `matchesTruncated` when an additional distinct value is found.
Result keys are `issueId,identifier,title,status,assigneeAgentId,updatedAt,matches,matchesTruncated`.
Each match has `value,field,label,excerpt,excerptTruncated,source`. Fields/labels are `title`/`Issue title`,
`description`/`Issue description`, `comment`/`Comment`, `document_title`/`Document title (<key>)`, and
`document_body`/`Document (<key>)`. Source has keys `type,issueId,commentId,documentId,documentKey` with
type `issue`, `comment` or `document` and unused keys null. For text longer than 180 UTF-16 units, center a window
on the hit (clamp to the text ends), collapse whitespace and add `…` on cut sides. Set `excerptTruncated` then.
Keep only issues with a match. Sort updated DESC then ID DESC, keep best `offset+limit+1` while batching. Page
after actual extraction. `hasMore` indicates a further row; `truncated` is that flag or any page match truncation.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 5 · Register and prove

In `crates/paperclip-server/src/lib.rs` put `pub mod routes_company_search;` after `routes_issues`, merge
`routes_company_search::routes()` after the issue merge and put both step 4 routes after the company issue
list in `ROUTE_CATALOG`, each with `&["get"]` and descriptions `Search a company` and `Extract task text matches`.
Use in-memory data and the production router for a route-mount smoke test. Unit-test the window with supplied instants.

| Test | Input | Expect |
|---|---|---|
| `search_rights_hide_other_companies` | Both paths as anonymous, own agent, cross-company agent, low-trust agent, viewer, member, admin, local board | Exact rights table |
| `search_me_uses_authenticated_user` | Two members assigned distinct tasks, same `me` query, then agent `me` | Only own assignment, then 403 |
| `extract_validates_inputs` | Missing/overlong contains, invalid kind/scope, invalid and out-of-range integers, combined dates | Exact first 400 error |
| `search_validates_and_paginates` | Bad sort, malformed UUID, unsupported list value; then valid sorted filters and nonzero offset | Exact errors; stable ordered page and accurate facets |
| `private_material_never_contributes` | Foreign and same-company private task/project, hidden task, private artifact, quarantined comment/doc as agent | No entries, highlights, count changes, facets or excerpts from them |
| `search_ranks_and_combines_sources` | Exact ID, phrase, shuffled title, comment/document evidence, typo and literal wildcard | Ranking bands, correct snippets/links including UTF-16 offsets, literal matches |
| `extract_deduplicates_and_caps_urls` | Same link in title/comment/doc, scheme-less URL, second distinct URL, `matchesPerIssue=1` | First source preserved, punctuation trimmed, match and response truncation flags |
| `budget_is_shared_and_slides` | Alternate routes 60 times, then a 61st call, different actor/company, invalid query and time advance | Combined 429 and exact headers/body, independent buckets, fresh capacity; validation costs no hit |
| `repeat_search_uses_live_content` | Search/extract twice, then edit/delete a comment and update a document | Identical until change, then new results without stale snippets |

Check with `cargo test -j 8 -p paperclip-server --lib routes_company_search`, then format and clippy from the guide.

## Differences

- The split says per peer. TypeScript keys by actor and company, so the port copies the Rust limiter shape with
  the upstream key and a shared window. Use the existing project-read company decision as the Rust baseline and
  trust resolution for bounded agents; the upstream `company_scope:read` action has no Rust arm.
- Use 404 for inaccessible companies. Task/project privacy uses the existing Rust tree and project readers.
  Rust lacks issue-label links, uploaded assets and work-product tables here. Labels match nothing and
  document artifacts are the available artifact source.
- Rust evaluates portable literal matching and conservative word typos instead of PostgreSQL trigram/regex
  predicates. Extract pages only actual matches. Date input uses the two named formats. See the specified
  bounded display, conversation and blocker projections. No raw Markdown image URL is projected.
- Credential-redacted text and agent quarantine filtering also govern counts and snippets. Nulls replace omission.

For the coordinator's check, see TypeScript `server/src/routes/issues.ts:2221,8471,8513`,
`server/src/services/company-search.ts`, `company-search-extract.ts`, `company-search-rate-limit.ts`, `task-search.ts`,
`packages/shared/src/validators/search.ts` and `server/src/__tests__/company-search-{service,extract-service,extract-routes,rate-limit-routes}.test.ts`.
