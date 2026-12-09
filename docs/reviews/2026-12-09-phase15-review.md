# Phase 1.5 review — commit `9309ebe` and fix batch

Two independent read-only reviews (security + correctness) ran against
the Phase 1.5 commit `9309ebe` (`checkpoint/0.1.1`). Verdicts agreed:
the cryptographic paths (HS256 run-token verify order, session/token
hashing, HKDF + AES-256-GCM provider, redaction core at the store
layer) are sound; the load-bearing defects were authorization-model
issues above the crypto. All Critical and High findings were fixed in
the follow-up commit (`checkpoint/0.1.2`); Mediums were fixed except
where noted as accepted residuals.

## Critical — fixed

- **C1 (security): open sign-up granted unscoped board to every
  registrant.** Any session became `Actor::Board{company_scope: None}`
  with no admin/membership check, so in a public authenticated
  deployment every later registrant could read/reveal/rotate every
  company secret. Fix: `Actor::Board` now carries `instance_admin` and
  `memberships`; `require_company` enforces scope/admin/membership
  (404 otherwise); sign-up defaults disabled in authenticated mode
  (zero-user bootstrap still allowed). Unscoped board keys keep their
  documented all-companies semantics.
- **C1/H2: board-claim redemption was not one-time under concurrency.**
  Check-then-mark with an unconditional update let two racing
  redemptions both mint owner accounts. Fix: atomic CAS consume
  (`consume_board_claim`, `used_at IS NULL AND expires_at > now`)
  before user creation; per-claim attempt counter (10 bad codes burn
  the claim); claim-mint restricted to local-implicit, session
  instance-admin, or the zero-admin bootstrap window.

## High — fixed

- **Strict mode did not gate agent secret resolve.** `resolve_secret`
  now rejects agents in strict mode; `get_secret` checks strict before
  fetching (existence oracle closed). Tests added.
- **Email uniqueness race + no normalization.** Migration 0005 adds a
  unique index on `lower(email)`; routes trim+lowercase; `create_user`
  maps violations to the same conflict error as the pre-check.
- **First-admin singleton race on Postgres.** Migration 0005 adds a
  partial unique index (`is_instance_admin = 1` rows); the loser of
  the race maps to `Ok(false)`.
- **Sign-in timing oracle.** Unknown-email and passwordless-account
  paths now run a dummy Argon2 verify; same generic 401.
- **Warn-only run-token persistence injected an always-401 token.**
  Heartbeat now injects `PAPERCLIP_RUN_TOKEN` only after the hash
  persists and self-verify passes; failures log at error level.
- **Migrations not crash/concurrency safe.** Each migration + ledger
  insert now runs in one transaction (both engines have transactional
  DDL). Residual: two processes booting concurrently against a fresh
  Postgres can still collide — an advisory lock is deferred to
  BACKLOG; crash-recovery (the common case) is fixed.
- **Rate limiter unbounded + shared-bucket lockout.** Map now prunes
  stale deques and sweeps past 4096 keys; sign-in/sign-up also check a
  per-email bucket. Residual: rotating-IP credential stuffing remains
  bounded only by Argon2 cost — per-account persistent counters are
  future work.

## Medium — fixed

- Secret create/patch/delete are now audit-logged
  (`secret.created/updated/deleted`, names only).
- Run-event `message` passes through `redact_text` at the store
  boundary; redaction keys/text parts widened (`master_key`,
  `session`, `pwd`, `passphrase`, `authorization`, `cookie`,
  `credential`, plus `Basic …` tokens).
- Session cookie is `Secure` in authenticated mode, not only when the
  operator remembered the public-exposure flag.
- AES-GCM now binds ciphertext to the immutable `company_id` via AAD
  (transplanted ciphertext fails decryption).
- Board-key `scopes` enforced: read-only keys (`read` without
  `write`/`admin`/`*`) are rejected 403 on mutating methods at
  extraction.
- Config: strict boolean parsing (typos error instead of silently
  defaulting), invalid `PAPERCLIP_INSTANCE_ID` errors, signing-secret
  length floor whenever set, secrets master key validated at startup
  (placeholder rejected, value never echoed).
- `responsible_user_id` DB errors now log a warning instead of
  silently falling back to `"unknown"`.
- Expired sessions swept opportunistically on sign-in; run-token hash
  cleared at settle; agent-config env always strips spoofed
  `PAPERCLIP_RUN_TOKEN`/`PAPERCLIP_RUN_ID`.
- Profile `image` is clearable (`null` clears, absent keeps) via a
  proper double-option deserializer, and the store's
  `Option<Option<_>>` bind no longer flattens clear into keep.

## Accepted residuals (documented, not hidden)

- Concurrent first boot of two processes against one fresh Postgres
  can still race migration application (advisory lock deferred).
- The process-global secrets provider binds to the first `Config`
  seen (single-config production is unaffected; the failure-cache
  behavior is fail-closed).
- A plain company member may still create a new company (they gain no
  rights inside it — `require_company` membership enforcement applies
  to its data). Instance-admin gating of company creation is a
  product decision for a later phase.
- Sign-up duplicate-email returns an explicit 409 (upstream-compatible
  enumeration trade-off); sign-in timing is equalized.
- Pre-1.0 stored secret ciphertexts from before the AAD change are
  unreadable by design.

## Verification of the fix batch

- 197 workspace tests green (24 added by the fix lanes), clippy
  `-D warnings` clean, `cargo audit` clean (319 deps).
- Live TCP smokes PASS: Phase 1 anonymous flow and the authenticated
  flow (sign-up → company → secret → wake → run-token API access,
  tamper rejected, run-id mismatch 422).
