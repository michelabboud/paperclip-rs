# P112 · Project tools for agents

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p112-project-tools`, from P111 · **Next** see `HANDOFF.md`

**What it is.** Agents get tools in their program for what the skills tell them to do: `list_projects`, `list_project_repositories`, `set_task_title`, and, unless their task is only to be answered or planned, `create_project` and `create_task`. `POST /api/mcp/project-tools` serves them over MCP to a run that works on a task. Claude, Codex and programs over ACP that can use MCP over HTTP are told where. With them come `view=summary` of the projects, and a new project that is made once for its key, with its description, status and repositories in one step.

**How.** `routes_project_tools.rs` calls the handlers of the ordinary requests as the run, so rights, checks and the activity feed are the same. `paperclip-db/src/new_projects.rs`, migration `0189_new_projects`. `ExecCtx::tools` in the adapters.

**Threats.**
- The token of a run stands in a file or among the arguments, where others on the host read it: programs take it from their environment (`PAPERCLIP_RUN_TOKEN`). Only over ACP it is sent, on the input of the program.
- A run goes on with the tools after it ended, or uses those of another mode: both are looked at for each call.
- Tools do more than requests can: they are these requests.

**Decisions.**
- **QB-a** As in TS, a Claude run has only the MCP servers that it is given here or in its settings (`extraArgs`), not those of the host or the folder it works in. This is new: until now it had those too. Where the owner of a host gives Claude an MCP setup of an organization, Claude refuses that flag and the run fails, as in TS.
- **QB-b** (differs from TS) An agent does not choose repositories from the list by their ids, as that list is read with sign-ins of people. It names addresses. `create_project` has only the fields that this server keeps.
- **QB-c** (differs from TS) Labels, the schema of the result and the channel that `create_task` says are kept. TS takes them and drops them. `requiredQualityReview` is refused, as there is none yet.
- **QB-d** A run without a task may make projects by request, as before, though it has no tools.
- **QB-f** Nobody watches a run, so Claude and Codex are told to use these tools without asking (`--allowedTools`, `default_tools_approval_mode`). They do nothing that the run could not do by request with the same token. Programs over ACP that ask first are still told no, as for everything they ask (`BACKLOG.md`).
- **QB-g** The key of a project counts for good, as in TS. Asked for again after it became private, it is not found.
- **QB-e** The tools call the server inside, and not over HTTP to itself.

**Checks.** `routes_project_tools::tests`, `the_tools_of_the_server_come_without_the_token` of both adapters, `acp_engine::tests::a_program_that_can_use_them_gets_the_tools_of_the_server`.
