# W3-13 — Connector event wake (`POST /api/instance/connector-events/wake`)

Plan: frozen from the W3-13 research workflow (5 primaries + critic; synthesis skeleton adopted). TS: `routes/connection-event-wake.ts`, `middleware/cloud-control.ts`, `services/cloud-runtime-identity.ts:480-661`, `services/connection-event-wake.ts`, test `cloud-control-task-drain.test.ts:248-262`. **No migration.** Lands in `routes_tool_cloud_connector.rs` (house-overlap rec. 1).

## Frozen decisions

- **OD-1 scope:** wake endpoint only. Other cloud-control endpoints (task-drain, lifecycle, ephemeral-enrollment, MCP ingress) are separate slices. Wrong-endpoint 400 applies within this route as: header present + non-POST method on the wake path ⇒ 400 `cloud_control_wrong_endpoint`; header absent + non-POST ⇒ 404 (TS fallthrough). Trailing-slash path normalized before gate.
- **OD-2 keys:** env `PAPERCLIP_CLOUD_RUNTIME_IDENTITY_JWKS` (JSON `{keys[]}`, kid unique match, kty OKP/crv Ed25519/use sig/alg EdDSA/no `d`, `x` required) + `PAPERCLIP_CLOUD_STACK_ID` must equal claims `sub`. Verbatim TS throw messages (surfaced as 401 body message).
- **OD-3 replay fence:** process-global `Mutex<HashMap<requestId, expMs>>`, consumed LAST after all checks pass (burn-last), lazy prune at expiry; `reset_cloud_control_replay_fence_for_tests()` seam pub(crate).
- **OD-4 receiver slot:** process-global `Mutex<Option<Arc<dyn Fn() + Send + Sync>>>`; `register_connection_event_wake(fn) -> unregister closure` with identity guard (delete only if same Arc), `has_connection_event_wake_receiver()`, no receiver ⇒ 503 verbatim (never 202-without-receiver). Live receiver (lease/ack events + poll loop) is follow-up **W3-13b**.
- **OD-5 actor:** handler takes headers+method only (cloud caller is not a house Actor); verifier result is the gate. Wake fn panic ⇒ caught ⇒ 500 (TS propagates to express handler; house divergence D1).
- **OD-6 crypto:** Ed25519 verify via openssl CLI (`pkeyutl -verify -rawin`, public PEM from JWKS `x` via existing SPKI prefix builder in cloud_crypto). Signing for tests via existing `ed25519_sign`.

## Contract (verbatim)

Header `x-paperclip-cloud-control` (trimmed). Absent ⇒ pass-through (route then 403s). POST gate order:
1. No header ⇒ 403 `{error:"cloud_control_required"}` (no Cache-Control).
2. Header present, verify fails (any TS throw) ⇒ 401 `{error:"invalid_cloud_control_assertion"}` (house envelope, message = TS code).
3. Verified ⇒ Cache-Control: no-store; receiver absent ⇒ 503 `{error:"connection_event_receiver_unavailable"}`; present ⇒ call wake once synchronously ⇒ 202 `{accepted:true}`.

Verifier (`verify_cloud_control_assertion(jws, expected_action)`), TS order:
compact 3-part JWS ⇒ header alg EdDSA + typ `paperclip-cloud-control+jwt` + kid ⇒ JWKS key ⇒ signature valid ⇒ claims shape (v=1, iss=`paperclip-cloud`, aud=`paperclip-cloud-control/v1`, sub/action/requestId strings, iat/exp integers) ⇒ stack bind (sub == env stack, env set) ⇒ action in closed list AND == expected ⇒ requestId (trimmed, ≤256) ⇒ lifetime (exp>now, iat ≤ now+30 skew, exp>iat, exp−iat ≤ 300) ⇒ non-task-drain body rules (bodySha256 present ⇒ reject; idleCapabilities present ⇒ reject for wake) ⇒ fence consume (requestId, exp+30) else already-used.

## Steps

- **S0** `cloud_crypto::ed25519_verify(public_raw, msg, sig) -> bool` via openssl. Check: sign→verify true; tampered false.
- **S1** Verifier + JWKS/stack env + fence (no route). Check: unit tests per throw branch (bad header, unknown kid, bad sig, wrong aud, stack mismatch, wrong action, expired, overlong lifetime, replay burns only after success).
- **S2** Receiver slot + wake route (any-method gate incl. 400/404 edges) in routes_tool_cloud_connector.rs. Check: route tests mirror drain test 248-262 (403/401/503/202/replay-401/fresh-202/count=2/unregister-503) + Cache-Control on 503/202 only + wrong-method 400.
- **S3** Close-out: fmt/clippy, regressions (cloud_connector, machine_signin), CI lane `routes_tool_cloud_connector`, commit/push/CI.

## Divergences

D1 wake-fn panic → 500 (TS: propagates) · D2 global (not per-owner) receiver slot + replay fence are process-global (TS WeakMap keyed by db owner; house has one AppState) · D3 error codes carried as house-envelope messages, not TS `{error:code}` bodies · D4 live event receiver deferred W3-13b (503 retryable by construction).
