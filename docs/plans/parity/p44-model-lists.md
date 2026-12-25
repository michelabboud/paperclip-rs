# P44 · Which models an agent can work with

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. TS: `GET /companies/:companyId/adapters/:type/models` and `…/detect-model` in
`routes/agents.ts`, `listAdapterModels` in `adapters/registry.ts`, `services/openrouter-models.ts` and the `models.ts` of the local adapters.
It is the first part of the adapter checks (P21); the test of an environment comes next.

**Goal.** Who makes or changes an agent chooses its model from a list. The list was empty.

**Threat sketch.** Anybody in the company, and any agent, can make the server ask Anthropic with its own key, or start `agent models`,
`opencode models` or `pi --list-models`. The words of these commands are fixed; no shell reads them. Each is asked at most once a minute, also
when it failed or nobody waited for the answer, and one at a time; Anthropic every five seconds if a new list is wanted. Of the variables of
the server the programs get those of the machine and of the makers of models, and no others. They run in the home folder of the one who runs
it, not where others could leave settings. Only the names of models are told, no error of a program and no key.

**`GET /companies/:id/adapters/:type/models`** gives `[{ id, label }]`:
1. what `PAPERCLIP_ADAPTER_MODELS` says for the type (`{"claude_local":[{"id":"…","label":"…"}]}`; one mistake, and all of it is ignored);
2. for `claude_local` with `ANTHROPIC_API_KEY` what Anthropic lists, then the known ones, newest of each family first; with Bedrock its names;
3. for `cursor`, `opencode_local` and `pi_local` what the program on this machine lists (`PAPERCLIP_OPENCODE_COMMAND`, `PAPERCLIP_PI_COMMAND`);
4. otherwise the known ones.

`refresh=true` asks Anthropic again at once. `opencode_local` with `provider=openrouter` gives the list of OpenRouter; with an `environmentId`
of another machine the known ones.

**`GET …/detect-model`** gives the model in `~/.hermes/config.yaml` for `hermes_local`, and null for all others.

`GET /api/adapters` now says how many models are known and whether there is anybody to ask.

**Decisions.**
- **ML-a** A failure is remembered for a minute too. TS starts the program again for each request, OpenCode up to three times.
- **ML-b** The list of OpenRouter can be a minute old even with `refresh`.
- **ML-c** `HOME` is what the server was started with. TS looks up the home folder of the user.
- **ML-d** There are no pools of connections here, so `poolId` is refused as one that nobody may use.

**Checks.** Tests in `services/adapter_models.rs`: the order, what the programs write, what the operator set, Anthropic asked once and out of
order, a program run once and without our secrets. In `routes_adapters.rs`: who may ask, OpenRouter, Hermes.
