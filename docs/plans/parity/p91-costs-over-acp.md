# P91 · Models, sessions and costs of agents over ACP

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p91-costs-over-acp`, from P90 · **Next** money held back while a run works

**What it is.** An agent can work through the Agent Client Protocol (`engine: "acp"`) instead of the command line of its program. Three things were wrong there, as seen in the sources of
`claude-agent-acp` 0.73 and `codex-acp` 1.6:
- What a run cost was not read, nor its tokens from the cache, so that it was booked without a price and no budget counted it.
- The model, the effort and the fast mode of the settings were not told to the program. It worked with whatever it takes by itself.
- A session that goes on failed when the program did not repeat its id, which the protocol does not ask for and Codex does not do.

TS: `acpx-engine/execute.ts` (`buildCodexStartupConfig`, `sessionConfigOptions`, `summarizeAcpxTurnUsage`), `acp.ts` of the adapters.

**How.** Claude, Gemini and Codex get the model when they start (`ANTHROPIC_MODEL`, `GEMINI_MODEL`, `CODEX_CONFIG`), Kimi in the session. The tokens are those of the answer to the prompt. The cost is what
the program tells of the session, less what it told before the turn. A run of Codex that is paid by use gets a list price (P90).

**Threats.** A run is booked with the costs of runs before it: only what came after the prompt counts. A setting makes a run fail that worked: see BK-a. What stands in `CODEX_CONFIG` stays.

**Decisions.**
- **BK-a** A run goes on, and says so in its log, when the program does not take the effort, as not every model has one. TS ends it. When Kimi does not take the model, the run ends, as in TS.
- **BK-b** Kimi gets the effort in its variable, as on the command line. TS leaves it out over ACP.
- **BK-c** `ANTHROPIC_MODEL` in the variables of an agent goes before its model, as in TS.
- **BK-d** Grok is told nothing, as before. TS has no ACP for it.

**Known limits.** A session over ACP only goes on when the settings name it: the server does not keep its id yet (BACKLOG). Codex tells over ACP what its last request to the model used, not the whole turn (`codex-acp` 1.6, `buildPromptUsage`), so that its price is less than what is billed. The run says so
(`usageBasis`), and so does its price. On the command line it is exact. The parts by model that Claude adds (`_meta.quota`) are not booked apart.

**Checks.** `vendor/acp_choices.rs`, `vendor/acp_engine.rs`.
