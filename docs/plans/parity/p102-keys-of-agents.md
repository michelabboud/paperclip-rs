# P102 · Each agent has a key of its own

Status: landed 2026-12-26 (ed8c2a9). Written 2026-12-26. Mode: production. **Lane** `lane/p102-keys-of-agents`, from P101 · **Next** see `HANDOFF.md`

**What it is.** An agent has one Ed25519 key pair for as long as it is there. Its program can sign with it, and others can check with the public half that it was this agent (TS `services/agent-identity.ts`).

**Addresses.** `GET /agents/:id/identity`: `algorithm`, `keyId`, `publicKeyPem`, `createdAt`, or null when the agent has none yet. Reading makes none. A program gets `PAPERCLIP_AGENT_KEY_ID`, `PAPERCLIP_AGENT_PUBLIC_KEY` and `PAPERCLIP_AGENT_PRIVATE_KEY`.

**Threats.**
- The private half gets out. It is sealed as secrets are, never answered, and hidden in the output of runs, also when a program writes it line by line, as JSON, or in pieces.
- An agent poses as another one. What its settings say under these names is dropped, and a key whose halves do not belong together is not used.
- A wrong master key makes all agents strangers. A key that cannot be opened stops the run, and no new one takes its place.

**Decisions.**
- **KA-a** An agent gets its key when it is hired, else with its first run.
- **KA-b** (differs from TS) When the key of a new agent cannot be made, the agent is there all the same and gets one later. In TS the hiring fails.
- **KA-c** (differs from TS) A server without a master key for secrets starts agents that have no key yet without one.
- **KA-e** (differs from TS) An agent of Cursor in the cloud gets no key: that program gets only what its settings say.
- **KA-d** The private key is written without its public half (PKCS#8 version 1), as others do; older versions of OpenSSL cannot read the other form.

**Also.** A secret that stood where streamed output of a run was cut into pieces was shown in two halves. That is over, for all secrets, and also for what programs that talk ACP say.

**Not here.** Nothing in the server checks such signatures yet; in TS that is `customer-success` (wave 5).

**Checks.** `services/agent_identity.rs`, `agent_key.rs` of the adapters (with the keys of RFC 8410).
