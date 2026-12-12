# Phase 40 contract — DL-D real adapters: GitHubRead HTTP client (HC), git snapshot subprocess (GS), production wiring (WL)

Status: PINNED for implementation. Blocked pins: E40-13 per-company limiter keys (sentinel interim pinned;
missing fact in E40-13). Inputs opened: prior research results 1–4 (full upstream bodies:
`skill-source-github-access.ts:78-142`, `skill-source-git-snapshot.ts:11-275`,
`skill-source-scan-limit.ts:4-45`, `github-skill-source.ts:13-19,43-46`, `company-skills.ts:553-554,2601-2737`,
`errors.ts:40-46`, `git-credentials.ts:144-148`); Rust
`services/skill_scan.rs:43-63,100-154,159-236,396-412,552,667,808-823,1337-1451,1457-1465,1524-1680,1880-1910,2229-2248,2347-2356,2545-2796`,
`services/skill_publish.rs:97-107`, `services/mod.rs:1-15`, `lib.rs:64-96,117-134`,
`config.rs:75-112,120-144,310-328`, `routes_skills.rs:3032-3089`, `paperclip-db/lib.rs:7537-7641`,
`plugin_host.rs:161-196`, `paperclip-adapters/lib.rs:769-807`, `paperclip-server/Cargo.toml:46-47`, workspace
`Cargo.toml:24,31`, `tests/routes_skills_import.rs:166-181` + `setup_with_rig`,
`paperclip-adapters/tests/hermes_gateway.rs:20-26,127-144`. Standing: fake/local fixtures only; zero external
network (bind `127.0.0.1:0` test servers and temp local git repos you create are allowed; ports 3100 and 10000
are leased elsewhere — never bind them); `CARGO_HOME=/tmp/pl-cargo-home`; no new direct dependencies; each lane
runs `cargo clippy --all-targets -- -D warnings` on touched crates and `cargo fmt --check` before finishing.

Substrate already landed (DL-A/DL-B/DL-C, reused verbatim): traits `GitHubRead` / `GitSkillSnapshot` /
`SkillAudit` (`skill_scan.rs:131-154,159-195,199-201`), `ScanError` incl. `NotFound` and
`TooManyRequests{msg,code,retry_after_seconds}` (`:43-63`), pure `SkillSourceScanLimiter` + `ScanPermit`
(`:1337-1451`), scan core call shapes — repo `api_read("/repos/{full_name}")` raw (`:1594-1599`), commits with
`encode_uri_component(tracking_ref)` (`:1616-1621`), `open_snapshot(OpenSnapshotInput{canonical, tracking_ref,
Some(resolved_sha)})` (`:1651-1663`), `release()` exactly once with release-error-replaces-result (`:1674-1679`)
—, `SkillScanReaders{github,audit}` bundle + loud `deferred()` (`:222-282`), `AppState.skill_scan` slot
(`lib.rs:73,93`), `scan_api_error` HTTP mapping (`skill_publish.rs:97-107`), `test_fakes` behind `test-support`
(`skill_scan.rs:2545`, `crates/paperclip-server/Cargo.toml:49-54`). DL-D is adapter implementation + install
only; the sole permitted scan-core amendment is E40-13 (owned permit). Phase 39's carried security MEDIUM is
normative here: the real HTTP client MUST percent-encode probe path segments (owner/repo/ref) — never
interpolate decoded segments raw (E40-2).

## 1. HTTP client lane (HC)

### E40-1 Module, struct, client construction (PINNED)

New `src/services/skill_github_http.rs` defining `pub struct HttpGitHubRead` implementing `GitHubRead`
(`skill_scan.rs:131-154`), plus the audit delegate (E40-15, same lane) and `production_skill_scan_readers`
(E40-16). Constructor is injection-only (no env read in this file): `HttpGitHubRead::new(base_url: String,
token: Option<String>)` strips one trailing `/` from `base_url`; the `reqwest::Client` is built once with
`redirect(Policy::none())`, `no_proxy()`, `timeout(30s)` — the hardened shape of `plugin_host.rs:187-196`
(`FETCH_TIMEOUT` 30s at `:161`) and workspace reqwest 0.13.5 `rustls` (`Cargo.toml:31`, server dep
`Cargo.toml:46`). DL-D MUST NOT reuse `StrictHttpFetcher` / `guard_url(allow_private=false)`
(`plugin_host.rs:184`): that guard refuses loopback fixtures and exists for plugin egress, not for an
operator-configured GitHub API base. The base URL is operator configuration, never request input (E40-16);
recorded: no SSRF pinning applies to this client.

### E40-2 Path guard + per-segment encoding (PINNED, Phase-39 MEDIUM)

`api_path` first applies the upstream wire guard (`skill-source-github-access.ts:93`): the raw `api_path` MUST
start with `/repos/` and MUST NOT contain `://` or start with `//`; violation ->
`ScanError::Unprocessable("Invalid GitHub repository request.")` and NO request is sent. Then the path is split
on `/`; each segment is percent-DECODED (`decode_uri_component`, `skill_scan.rs:827`, malformed escape -> same
`Unprocessable`, no request) and re-ENCODED with `encode_uri_component` (`skill_scan.rs:808`,
`encodeURIComponent` set), rejoined with `/`, and appended to the trimmed base. Decode-then-encode is idempotent
for the pre-encoded ref segment the scan core already emits (`skill_scan.rs:1619`) and encodes raw decoded
segments from the route probe (`routes_skills.rs:3062-3067`, candidate pre-encoded, owner/repo raw after the
charset gate at `:3036-3046`) — format!-into-URL raw interpolation is forbidden. Defense in depth before any
request: a decoded segment equal to `.` or `..` in any position -> `Unprocessable` (no request; reqwest `Url`
dot-segment normalization must never see one); when the decoded shape is `/repos/{owner}/{repo}/...`, owner and
repo MUST each match `[A-Za-z0-9_.-]+` and not be `.`/`..` (the db parser charset,
`paperclip-db/lib.rs:7598-7613`) else `Unprocessable` (no request). Empty interior segments pass through as
empty.

### E40-3 Request shape, token, timeout, body cap (PINNED)

GET only. Headers per upstream (`skill-source-github-access.ts:96-99`): `Accept: application/vnd.github+json`,
`X-GitHub-Api-Version: 2022-11-28`, and `Authorization: Bearer <token>` ONLY when the constructor token is
`Some` and non-empty after trim (empty/whitespace = anonymous, no header). The token NEVER appears in logs,
error messages, `Display`, or tracing spans; transport error detail may be logged server-side without
headers/URL query. Cancellation: the send races `cancel.cancelled()`; token fire -> `ScanError::Cancelled`. The
30s client timeout bounds the whole exchange (upstream `AbortSignal.timeout(30_000)` + caller signal, `:95,98`).
Success body is read with a named cap `GITHUB_API_BODY_CAP: usize = 8 * 1024 * 1024` (repo/commit payloads are
small; upstream `response.json()` is uncapped — recorded hardening divergence): over-cap ->
`ScanError::Provider("GitHub request failed. Try again.")`. Error-response bodies are NEVER read (upstream
parity).

### E40-4 Status mapping (PINNED)

Verbatim upstream messages (`skill-source-github-access.ts:100-114`, opened; RS carriers per
`skill_scan.rs:43-63` / `skill_publish.rs:97-107`):

| upstream result | condition | RS return |
|---|---|---|
| 200 + JSON | — | `Ok(Value)` |
| limited | 429, or 403 + `x-ratelimit-remaining: 0` | `TooManyRequests` (E40-5) |
| ref unavailable | 422 on `/repos/{o}/{r}/commits/{ref}` (regex `:102`) | `Unprocessable` ref message |
| 404 | otherwise | `NotFound` 404 message |
| denied | 401/403 not limited | `Unprocessable` denied message |
| other non-2xx | incl. 422 elsewhere, 5xx, 3xx | `Unprocessable` generic message |

Messages verbatim: limited `GitHub request limit reached. Try again after the limit resets or use another GitHub
connection.`; ref `The tracked GitHub branch or revision is unavailable. Use the repository’s default branch or
update its configured ref.` (curly `’`); 404 `Repository, branch, or file is unavailable. Check the URL and
GitHub repository access.`; denied `GitHub denied repository access. Reconnect GitHub or choose an authorized
connection.`; generic `GitHub could not complete the read. Try again.` Upstream carries
`details{code,status,retryAfterMs?}` on a 422 `HttpError` (recorded divergence: RS `TooManyRequests` answers
HTTP 429 via `scan_api_error`, `NotFound` answers 422 — the variant, not the upstream status, is the carrier;
`code` strings ride only on `TooManyRequests`, E40-5). The 422-commits regex is tested against the ENCODED wire
path (E40-2 output; same shape, segments contain no literal `/`).

### E40-5 Rate-limit retry parsing (PINNED)

Limited detection exactly as upstream `:101` (E40-4 table). `retry_after_ms` computed only for limited
responses, upstream inline semantics (`:108-112` — NOT the catalog helper `providerRetryAt`, which the scan path
never uses): if `retry-after` header is all digits -> seconds × 1000; else if present -> HTTP-date parse − now
(IMF-fixdate; parse failure falls through); else `x-ratelimit-reset` (epoch seconds) × 1000 − now. Attach only
when finite and > 0 (upstream `:113-114`); garbage reset (`Number(...)` → NaN upstream) simply omits. RS
carrier: `TooManyRequests{msg: <limited message>, code: "skill_source_github_rate_limited", retry_after_seconds:
ceil(retry_after_ms/1000)}`, defaulting to 60 when no usable value results (the limiter's minute default,
E40-13). No 24h cap in the scan path (catalog-helper divergence recorded in research; do not import it).
Response body unread (E40-3).

### E40-6 Transport errors + identity (PINNED)

Transport failures (connect/DNS/TLS/send, 30s timeout, over-cap body, non-JSON 200) ->
`ScanError::Provider("GitHub request failed. Try again.")` sanitized — reqwest error text is never surfaced (it
can embed the URL). Recorded divergence: upstream throws all non-OK statuses as 422-with-details and lets fetch
rejects propagate; RS keeps upstream STATUS messages as `Unprocessable` 422 (E40-4) and reserves `Provider`
(500) for transport only. Redirects surface as responses under `Policy::none()` and land in E40-4 `other`
(upstream `redirect:'error'` throws — recorded). Identity: `connection_id()` / `grant_id()` keep the trait
defaults (`None`, `skill_scan.rs:142-147`). No candidate fallback, no force-refresh (upstream multi-candidate
reader is out of scope: one deployment token or anonymous, E40-16); the scan core's `connection_id` capture
(`:1671`) therefore stamps `None` and the wire-`connectionId` stamp fallback (routes, Phase 39) is unchanged.

## 2. Git snapshot lane (GS)

### E40-7 Module + opener shape (PINNED)

New `src/services/skill_git_snapshot.rs` implementing `GitSkillSnapshot` (`skill_scan.rs:159-195`) over a bare
repo fetched by subprocess. Fixed opener contract (HC calls it; GS develops against it independently): `pub
async fn open_git_skill_snapshot(input: OpenSnapshotInput, token: Option<&str>, opts: GitSnapshotOpenOptions) ->
Result<Arc<dyn GitSkillSnapshot>, ScanError>` with `pub struct GitSnapshotOpenOptions { pub cancel:
CancellationToken, pub on_download: Option<Arc<dyn Fn(DownloadProgress) + Send + Sync>>, pub before_download:
Option<Arc<dyn Fn() -> Result<(), ScanError>>>, pub allow_file_protocol: bool }` (mirrors upstream options
`skill-source-git-snapshot.ts:24` + the E40-9 test seam). No cache in DL-D v1 (divergence below): every open
fetches; `release()` deletes. Upstream's in-memory cache (keyed `cacheScope:repoUrl:commitSha`, TTL 10min, max
4, `:29-31,237-249`) is a perf optimization deferred whole — recorded, not partially replicated.

### E40-8 Input validation before argv (PINNED)

Mirrors upstream opener guard (`:241`): https form MUST parse via `parse_github_skill_repository_url`
(`paperclip-db/lib.rs:7564-7641`), MUST carry no `tracking_ref`, and `commit_sha` when present MUST be 40-hex
(`is_valid_commit_sha`, `skill_scan.rs:552`); violation -> `Unprocessable("Invalid GitHub snapshot request.")`
with NO subprocess spawned. Fetch URL derivation: canonical `repository_url` + `.git` (the parser lowercases and
strips `.git`, `:7637`) — the caller's raw URL never reaches argv. Test seam: `file://` URLs pass through
verbatim (no `.git` append) ONLY when `allow_file_protocol` is true (production construction always false,
E40-16); otherwise a `file://` input is the same `Unprocessable`. When `commit_sha` is `None` and `ref` is not
40-hex, the ref is validated by `git check-ref-format --branch <ref>` as the first git call (upstream `:255`);
failure -> E40-12 mapping. When `commit_sha` is `Some` (the scan-core path, `:1656`) the ref never reaches argv.
No shell anywhere: `tokio::process::Command` with argv arrays (workspace tokio `process` feature,
`Cargo.toml:24`).

### E40-9 Exact argv sequence + hardening (PINNED)

Every git invocation: `git -c core.hooksPath=<devnull> -c init.templateDir= -c protocol.allow=never -c
protocol.https.allow=always -c http.followRedirects=false -c gc.auto=0 -c maintenance.auto=false <argv>`
(upstream prefix `:81`; `<devnull>` = `OsStr` `/dev/null` on unix), cwd = temp dir (E40-10), own process group
(`process_group(0)` + `kill_on_drop(true)`, adapters precedent `paperclip-adapters/lib.rs:769-807`). Sequence
(upstream `:252-264`, opened): (1) `init --bare --quiet .`; (2) optional `check-ref-format --branch <ref>`
(E40-8); (3) `-c fetch.unpackLimit=1 fetch --depth=1 --no-tags --no-recurse-submodules --no-auto-maintenance
--progress -- <fetch_url> <commit_sha ?? ref>`; (4) `rev-parse --verify FETCH_HEAD^{commit}` — output MUST be
40-hex and MUST equal pinned `commit_sha` when given, else `Unprocessable("The downloaded commit did not match
the requested snapshot.")`; (5) `rev-parse --verify <commit>^{tree}` — 40-hex else `Unprocessable("Git did not
return an immutable tree.")`; (6) `ls-tree -r -l -z --full-tree <commit>` (E40-11). NO
clone/checkout/sparse-checkout ever. Environment: `env_clear()` + allowlist `PATH`, `SystemRoot`, `TMPDIR` only,
plus `LANG=C`, `LC_ALL=C`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_SYSTEM=<devnull>`,
`GIT_CONFIG_GLOBAL=<devnull>`, `GIT_ASKPASS=`, `SSH_ASKPASS=`, `GIT_NO_REPLACE_OBJECTS=1`,
`GIT_TERMINAL_PROMPT=0` (upstream `gitEnvironment` `:47-61`). Token channels (never argv, never URL): env
`PAPERCLIP_GIT_TOKEN`/`GH_TOKEN`/`GITHUB_TOKEN` when token non-empty (`git-credentials.ts:144-148`), plus —
github.com fetch only — env-config extraHeader `GIT_CONFIG_KEY_<n>=http.https://github.com/.extraHeader`,
`GIT_CONFIG_VALUE_<n>=Authorization: Basic base64(x-access-token:<token>)` with `GIT_CONFIG_COUNT` incremented
(upstream `:51-55`), redirects already off. `protocol.file.allow=always` is added ONLY under
`allow_file_protocol` (E40-8 test seam).

### E40-10 Temp-dir lifecycle + timeout/kill/caps/progress (PINNED)

Temp dir: `std::env::temp_dir()/paperclip-skill-git-<uuid v4>` (upstream `mkdtemp paperclip-skill-git-` `:252`),
created `0o700` on unix, held by an RAII guard whose `Drop` removes the tree recursively (best-effort) —
covering success, error, cancellation, and panic-unwind paths alike; the guard is disarmed only by explicit
`release()` deletion (upstream finally-rm `:272-275`, discard `:177-183`). Uncached v1 (E40-7): `release()`
deletes and is idempotent; blob reads after release -> `Unprocessable("Invalid snapshot file.")`. Per-invocation
budget (upstream `runGit` `:81-153`): 180s wall-clock per git call; on timeout or cancel, SIGTERM the process
GROUP (`nix` signal/process, server dep `Cargo.toml:47`; fallback child-kill when no pid), SIGKILL after 1s if
still live; child stdin/stdout/stderr piped, `kill_on_drop(true)`. Cancel token fired -> `ScanError::Cancelled`
(never the upstream interrupted string). Download cap 128MiB (`MAX_DOWNLOAD_BYTES` `:27`): directory size polled
every 250ms during fetch only, plus post-fetch check; breach -> `Unprocessable("Repository download exceeds the
128 MB limit. Use a smaller skills repository.")`. Timeout -> `Unprocessable("Repository download timed out. Try
again or use a smaller repository.")`. Stdout cap 32MiB (`MAX_TREE_BYTES` `:28`) for tree/rev-parse calls;
breach -> `Unprocessable("Repository contents exceed the scan limit. Use a smaller skills repository.")`.
Stderr: tail-capped 8192 chars, NEVER forwarded to logs/UI/errors; only numeric `Receiving objects`/`Resolving
deltas` progress is parsed (`:35-41`) and reported via `on_download`.

### E40-11 Enumeration + blob reads (PINNED)

`ls-tree -r -l -z` output split on NUL; each record `<mode6> <blob|commit> <sha40> <size|->\t<path>` (regex
`:165-175`, opened): non-UTF8 output -> `Unprocessable("Repository paths must use UTF-8.")`; malformed record ->
`Unprocessable("Git returned an incomplete repository tree.")`; >100,000 entries -> `Unprocessable("Repository
exceeds the 100,000 file scan limit.")`. Entries are returned VERBATIM as `TreeEntry` (`skill_scan.rs:100-106`)
— trees never appear (`-r`), and symlink (`120000`) / submodule (`commit`) rows are INCLUDED; mode filtering,
warnings, and executable-bit handling stay scan-core-owned (`:1905-1910` roots filter; `:2229+`), the snapshot
only preserves modes. `commit_sha()`/`tree_sha()`/`download_bytes()` return the E40-9 step-4/5 values and the
post-fetch directory size. `read_blob`: pre-checks sha 40-hex, `type_=="blob"`, declared size ≤1MiB (violation
-> `Unprocessable("Invalid snapshot file.")`), then `cat-file blob <sha>` with 1MiB stdout cap (`:192`).
`read_blobs`: batch impl with `has_read_blobs()==true` — pre-checks every entry (sha/type/mode ∈
{100644,100755}/size ≤1MiB, count ≤9,990; violation -> `Unprocessable("Invalid repository file batch.")` /
declared total >61MiB -> `Unprocessable("Repository package exceeds the 61 MB runtime limit.")`), dedupes by
sha, one `cat-file --batch` with stdin sha list, strict header `<sha> blob <size>` + LF framing validation
(`:207-210`); any mismatch -> `Unprocessable("Git returned an incomplete repository file batch.")`. Snapshot
errors are NEVER `RepositoryPackageExceeds` (fallback dispatch stays scan-core's, `:1477`).

### E40-12 Git error mapping (PINNED)

Non-zero exit, stderr regexes verbatim (`:150-153`): denied (`authentication failed|could not read Username|
repository not found|HTTP 40[13]|returned error: 40[13]`) -> `Unprocessable("GitHub denied repository access.
Reconnect GitHub or choose an authorized connection.")`; ref-missing (`couldn't find remote ref|not our
ref|invalid refspec`) -> `Unprocessable("The repository branch or commit is unavailable. Check the URL and try
again.")`; else -> `Unprocessable("Could not download the GitHub repository. Check your connection and try
again.")`. Recorded divergence: upstream `details.status` 401/422 drives multi-candidate fallback (E40-6, out of
scope); RS collapses all three to `Unprocessable` 422, and snapshot failures NEVER return `NotFound` (probe
continuation is `api_path` only, `routes_skills.rs:3078`). Spawn ENOENT (no git binary) -> `Unprocessable("Git
is required to import repositories. Install Git on the Paperclip server and try again.")`; other spawn failure
-> `Unprocessable("Could not start the repository download. Try again.")`. Boot NEVER probes for git (missing
git surfaces per-scan, upstream parity).

### E40-13 Limiter wiring (PINNED interim; per-company keys BLOCKED)

Reader-internal application (upstream singleton + `withScan` wrap, `skill-source-github-access.ts:8-10,121-126`;
`github-skill-source.ts:43-46`): `HttpGitHubRead` owns `Arc<SkillSourceScanLimiter<fn() -> u64>>` (clock = unix
millis) and overrides `with_scan` to acquire → run op → release in finally; standalone `open_snapshot` without
an active lease acquires its own permit held by the HC snapshot wrapper until `release()` (upstream ownsLease
`:127-142`). Defaults are the landed pure port verbatim (caller active 1 / scans 30/min / downloads 6/min;
company active 2 / 60 / 12; 60s rolling window; denied-not-charged; idempotent release) —
`skill_scan.rs:1358-1381,1406-1451` = `skill-source-scan-limit.ts:13-16`. Sole scan-core amendment: `ScanPermit`
becomes OWNED — `ScanPermit<F>{limiter: Arc<SkillSourceScanLimiter<F>>}` (drop `<'a>`), `acquire(self:
&Arc<Self>, company, caller)`, plus `pub type SharedScanPermit<F> = Arc<Mutex<ScanPermit<F>>>` stored on the
reader during `with_scan` (the upstream `scanLease` variable) so `open_snapshot` can charge it; HC lane owns
this edit + updating DL-A limiter unit tests (`skill_scan.rs:4072+`). INTERIM KEYS (honest minimal): sentinel
`(company_id, caller_id) = ("dl-d-sentinel", "dl-d-sentinel")` process-wide — effective caps are the caller
bucket (1 concurrent / 30 scans / 6 downloads), company bucket never binds first. BLOCKED: true per-(company,
caller) derivation. Missing fact: `with_scan` receives only `BoxFuture` (`skill_scan.rs:148-153`); `ScanOptions`
(`:396-412`) and `OpenSnapshotInput` (`:116-120`) carry no company/caller; the `AppState` slot is a process
singleton (`lib.rs:73`). A follow-up phase must pin the trait-signature extension + route threading (routes hold
`Actor` + company) before fairness is claimed.

### E40-14 Download charging point (PINNED)

`before_download` is charged exactly once per fetch, AFTER the GS global concurrency check and BEFORE any
subprocess (upstream `:247-248` — cache-hit early return `:245` is moot under uncached v1, E40-7): GS opener
first checks the module-global `activeDownloads >= 2` (`AtomicUsize` guard, RAII-dec) -> `Unprocessable("Other
repositories are downloading. Try again when they finish.")`, then invokes `opts.before_download` (permit
charge; `TooManyRequests` code `skill_source_scan_limited`, retry 60, `skill_scan.rs:1358-1381`), then fetches.
Failed fetches still count (charged pre-fetch, upstream test semantics). HC supplies the closure: clones of the
reader-stored shared permit (E40-13) under `with_scan`, else the standalone permit. Validation failures (E40-8)
charge NOTHING (no fetch attempted) — recorded ordering vs upstream, where the guard also precedes
`beforeDownload`.

### E40-15 SkillAudit delegate (PINNED — in-memory port, no HTTP)

Upstream audit is IN-PROCESS, no HTTP/config delegate exists (`company-skills.ts:2724-2737` temp-dir wrapper +
`:2601-2722` body, opened). New `src/services/skill_audit.rs`: `LocalSkillAudit` implements `SkillAudit`
(`skill_scan.rs:199-201`) directly on `&[InventoryFile]` — NO temp dir, NO HTTP (recorded divergence: upstream
writes `0o600` files then re-reads them via `collectSkillFileBytes`; findings are identical operating on the
in-memory bytes: `content` bytes, base64-decoded when `encoding == Some("base64")` via the existing `base64`
dep). `file.kind` is used AS-IS (scan core already classified it, `skill_scan.rs:667,2193,2331`). Per-file loop
in upstream order: size >1MiB (1024*1024, `:554`) -> `oversized_file` error `Skill file exceeds 1048576 bytes.`;
binary = NUL byte or U+FFFD in lossy decode — kind ≠ asset + binary -> `non_text_file` error `Non-asset skill
files must be UTF-8 text.` + skip file; kind ∈ {asset, script, other} -> `{kind}_trust` warning `Skill includes
a {kind} file.`; asset + binary -> skip patterns. Patterns (hand-rolled std-only case-insensitive ASCII scanning
— NO regex crate exists in the workspace and none is added; implement upstream semantics: `\b` =
non-`[A-Za-z0-9_]` neighbor, `[\s\S]{0,160}` = any chars incl. newline within 160): `remote_fetch_exec` error
`Remote-fetch or dynamic execution pattern is not allowed.` (curl|wget …160… `|` sh|bash, `bash -c`,
`eval(`/`eval "`/`eval '`/`eval $`, `python -c`, `node -e`; plus script-kind-only `eval` statement at command
position); `secret_exfiltration` error `Secret exfiltration pattern is not allowed.` (cat|printenv|env|grep
…160… (.aws/credentials|.ssh/|.npmrc|id_rsa|API_KEY|TOKEN|SECRET) …160… curl|wget|nc|netcat|scp);
`network_reference` warning `Skill content references network-capable commands or URLs.`; `secret_reference`
warning `Skill content references environment variables or secret-like values.`; markdown relative links missing
from the file set -> `broken_internal_link` warning `Markdown link target is missing: {link}` (skip
`^(https?:|mailto:|#)`, strip `#fragment`, posix-join dirname). `require_entrypoint` arm: no `SKILL.md` ->
`missing_skill_md` error `Skill inventory does not contain SKILL.md.` (path `SKILL.md`); `SKILL.md` present but
not starting `---\n` or no frontmatter `name` (reuse scan-core `parse_frontmatter`, `:2210` — HC lane makes it
`pub(crate)` if needed) -> `invalid_frontmatter` error `SKILL.md must contain valid frontmatter with a name.`.
Structurally absent (do not implement): `inventory_mismatch`, `origin_unavailable`, `local_modifications`
(temp-dir round-trip artifacts; upstream synthetic skill has `metadata: null`). Findings sorted byte-order by
(severity, code, path) — upstream `localeCompare` sort, E37-10 byte-order precedent. Infallible by signature:
lossy decode, never panic on odd UTF-8/empty input.

### E40-16 AppState install + Config (PINNED)

HC provides `production_skill_scan_readers(base_url: &str, token: Option<&str>) -> SkillScanReaders` (reader +
audit TOGETHER, E39-1 must). `Config` gains two fields (`config.rs:75-112`, assembly `:310-328`, `get()`
empty-means-unset `:168`): `github_api_base_url: String` from `PAPERCLIP_GITHUB_API_BASE_URL`, default
`https://api.github.com`; `github_token: Option<String>` from `PAPERCLIP_GITHUB_TOKEN` (unset/empty =
anonymous). Token secrecy follows the existing `signing_secret` precedent (`config.rs:84`): never
formatted/logged; WL lane greps that no site formats `Config`/`github_token` with `{:?}` (scrub if found).
`AppState::new` (`lib.rs:93`) swaps `SkillScanReaders::deferred()` for
`production_skill_scan_readers(&config.github_api_base_url, config.github_token.as_deref())` and updates the
slot doc comment (`:70-72`). `SkillScanReaders::deferred()` and the `Deferred*` types STAY (unit assertions on
the loud message remain valid; tests still assign fakes post-construction, `tests/routes_skills_import.rs`
`setup_with_rig`). `main.rs` unchanged (it already goes through `AppState::new`, `main.rs:142`). Client-build
failure (TLS misconfig only) panics with a static message via `expect` — no boot probe for git or network
(E40-12).

## 3. Worker + non-goals

E39-24 stands: `skill_source_worker.rs` is NOT modified and does NOT call publish/scan in DL-D (Store-only
ticker, no reader injection); worker publish swap-in is a later phase once production readers exist behind
`AppState` (they now do — swap-in still needs the lease protocol, out of scope). Non-goals (explicit):
per-connection grant resolution and `connectionId` verification (`connection_id`/`grant_id` = `None`, E40-6;
wire claim persisted unverified via stamp fallback — Phase 39 carried LOW unchanged); multi-candidate fallback /
force-refresh; snapshot cache (E40-7); branches lister, discovery/preview/refresh/disconnect routes; legacy
import arm; snapshots table / package store (0055 columns stay NULL); HTTP request-abort cancellation wiring
(fresh token per request, E39-1 stance); per-company limiter fairness (E40-13 BLOCKED); new dependencies (no
regex, tempfile, or mock-server crates — std + existing reqwest/nix/tokio/base64 only).

## 4. Lanes (disjoint files, sequenced)

- HC (first; server crate): NEW `src/services/skill_github_http.rs`
(E40-1..E40-6, E40-13/E40-14 HC side, E40-16 factory), NEW `src/services/skill_audit.rs` (E40-15),
`src/services/skill_scan.rs` (E40-13 owned-permit amendment + its DL-A unit tests + `parse_frontmatter`
visibility only), `src/services/mod.rs` (register both new modules), NEW `tests/skill_github_http.rs`, NEW
`tests/skill_audit.rs`.
- GS (parallel with HC; disjoint except `mod.rs`): NEW
`src/services/skill_git_snapshot.rs` (E40-7..E40-12, E40-14 GS side), NEW `tests/skill_git_snapshot.rs`.
`mod.rs` GS line is appended by GS after HC lands (sequenced single-line appends, no overlap — the only shared
file, called out here per Phase 39 precedent).
- WL (after HC + GS): `src/lib.rs` (E40-16 install + doc),
`src/config.rs` (E40-16 fields), NEW `tests/skill_scan_wiring.rs`. No route edits (DL-C glue already calls
`api_path`/`open_snapshot`); no DB lane, no migration; catalog unchanged (286 paths / 375 ops). Sequence: HC ∥
GS (`mod.rs` sequenced HC→GS) → WL.

## 5. Test plan (per lane; local fixtures only, zero external network)

HC (`tests/skill_github_http.rs`): hand-rolled tokio `TcpListener::bind(127.0.0.1:0)` stub with `Recorded`
capture (precedent `hermes_gateway.rs:20-26,127-144`); inject `base_url=http://127.0.0.1:{port}` by constructing
`HttpGitHubRead` directly (never process env). Cases: 200 JSON pass-through; captured request path
percent-encoded per segment (ref `feat/x y?` -> `feat%2Fx%20y%3F`, owner/repo unchanged); `.`/`..` segment and
non-`/repos/` path -> error with ZERO recorded requests; 404 -> `NotFound`; 429 + `retry-after: 120` ->
`TooManyRequests{code,120}`; 403 + `x-ratelimit-remaining: 0` + reset -> `TooManyRequests`; 403 -> denied
`Unprocessable`; 422 commits -> ref message; 422 other / 500 / 302 -> generic; `Authorization` present iff token
set; token substring absent from every error string. HC audit (`tests/skill_audit.rs`): positive+negative per
pattern (curl-pipe-sh, `bash -c`, script `eval`, exfil triple, benign https link = warning only, `$TOKEN` =
warning only, clean file = none), `missing_skill_md`, `invalid_frontmatter`, binary non-asset, trust warnings,
broken link, sort order, `require_entrypoint=false`. GS (`tests/skill_git_snapshot.rs`): std-only temp fixture
(`temp_dir` + `Uuid::now_v7`, precedent `routes_skills_import.rs:166-181`): fixture work repo via `Command` git
(per-command `-c user.name/email`), `clone --bare`, opener with `allow_file_protocol=true` over `file://`.
Cases: entries preserve 100644/100755/120000 modes + subdir paths; commit/tree sha correct; `read_blob` bytes;
`read_blobs` batch round-trip incl. >1MiB declared drop; `release()` removes dir + post-release read errors; bad
sha -> `Invalid snapshot request.`; unknown ref -> ref-unavailable message; pre-cancelled token -> `Cancelled`.
If no `git` binary exists the fixture tests instead assert the E40-12 ENOENT mapping (conditional, never silent
skip). WL (`tests/skill_scan_wiring.rs`): `Config::from_getter` with stub base -> `AppState::new` -> `api_path`
hits stub (not the deferred Provider message); unset env -> default base field value; existing fake-assignment
route tests stay green unmodified. Every lane: `cargo clippy --all-targets -- -D warnings` on `paperclip-server`
+ `cargo fmt --check`, `CARGO_HOME=/tmp/pl-cargo-home`.

## 6. Close-out (coordinator fills at landing)

Outcomes per lane (landed): HC HTTP reader + in-memory audit
PASS as bounded (E40-1..6, E40-15): per-segment decode-then-
encode with owner/repo charset + dot-segment rejection and
zero requests on guard failure, upstream status mapping
(404->NotFound, limited->TooManyRequests with retry-after /
reset / HTTP-date parsing, others sanitized), deployment
token-or-anonymous (`PAPERCLIP_GITHUB_TOKEN`), 8MiB body cap,
`connection_id`/`grant_id` stay None (grant resolution is a
later phase). GS git snapshot PASS as bounded (E40-7..12):
bare-init + shallow fetch + rev-parse + ls-tree + cat-file
under hardened argv/env (token env/extraHeader only), RAII
0700 temp dir, 180s TERM->KILL group kill, 128MiB/32MiB caps;
uncached v1 (upstream 10min/4-entry cache deferred whole).
Limiter (E40-13/14): wired reader-internal with landed
defaults, sentinel keys interim — per-(company,caller) keys
BLOCKED on a trait-level channel (follow-up pin required).
Audit (E40-15): real in-memory port of the pinned patterns
(no HTTP delegate exists upstream — R2 evidence; the
upstream temp-dir round-trip is not replicated). Wiring
(E40-16): `PAPERCLIP_GITHUB_API_BASE_URL` (default
`https://api.github.com`) + `PAPERCLIP_GITHUB_TOKEN` config;
`AppState::new` installs production reader+audit together;
`SkillScanReaders::deferred()` retained for tests (create
suite fallout fix: explicit post-construction assignment).

Reviews: security 0 BLOCKER / 0 MEDIUM / 4 LOW; correctness
F1 MEDIUM (`with_scan` future-drop limiter wedge) + F2/F3
LOW. Gap-fix fixed F1 (RAII `ActiveScanGuard`), F2 (bounded
pump joins), temp-dir chmod (DirBuilder 0700 + propagated
failure), Config Debug (manual redacting impl) — each
mutation-proven. Carried LOW: F3 retry-after fallthrough
diverges from upstream ternary but matches pinned E40-5;
operator-only http base URL accepted-risk per E40-1.

Hexe parallel lanes (owner-directed, subscription profiles
only — `ari-sol` gpt-6.2-sol; the one API-billed dispatch
was stopped on owner instruction with zero harvest):
security lane exit 0, four fixes harvested by coordinator
(probe repo/ref validation incl. malformed `.git`, exact
commit-integrity check before snapshot reads, fixed reader
diagnostic messages, probe bounds: 64KiB URL, 255-char ref,
non-default port rejection); its lib.rs doc hunk superseded
by E40-16 wording and excluded. Correctness lane ended
hexe exit 9 at finalization (child process code 0, receipt
unconfirmed, no result text); its worktree was identified
by elimination and coordinator-harvested after full-diff
review: explicit-null rejection for optional create fields
(except nullable `connectionId`), npx slug normalization
aligned to candidate-name normalization, repo-mode
re-inspection entrypoint errors (missing/binary SKILL.md),
plus route tests discharging the Phase 39 carried LOWs
(E39-17 HEAD-match, E39-18 rescan, E39-19 union-prev, slash-
ref longest probe, MC optional fields). Its probe strip-
then-validate hunk was subsumed by the security validator
(its `%2egit` traversal cases pass under merged code);
coordinator aligned its longest-ref test sha to the rig
snapshot commit for the new commit-integrity check, and
the deferred-reader import test to explicit
`SkillScanReaders::deferred()` assignment (E40-16 pattern).

Gates: fmt `--check` clean; enumeration exactly 1578;
full workspace 1564 passed + 1 load flake
(`vendor::cursor_cloud` cancel test, isolated-green);
targeted clippy `-p paperclip-server -p paperclip-db`
`-D warnings` clean (workspace clippy was clean lane-side
in gap-fix; coordinator targeted under hygiene #4 disk
emergency with `CARGO_INCREMENTAL=0`); audit 0
vulnerabilities (1 allowed chrono); catalog recount
unchanged 286/375; Cargo.lock version-lines only (zero
new dependencies); no migration (through 0055); both
smokes PASS; scenarios 10/10 (two 8/10 runs under 99%
disk / load-30 pressure, then 10/10 twice on the same
binary after recovery). Hygiene #4: mid-phase
`cargo clean` removed 32.1GiB; bridge replies sent
(streams 1797084264421-0, 1797085784268-0). Ports
3100/10000 never bound by tests (127.0.0.1:0 stubs and
temp local git only). Next: Phase 41 — per-connection
grant resolution (E40-6/E40-13 follow-ups) + connection
grants/runtime, worker publish swap-in (E39-24).


