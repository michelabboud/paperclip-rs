# P114 · Goals of sessions

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p114-session-goals`, from P113 · **Next** P115, actions and activity of chats (W5-07)

**What it is.** `GET /api/issues/{id}/runner-goal` and `POST …/runner-goal/actions`. In the original an agent of Paperclip Runner can be given a goal that its session keeps to across runs. All other agents are told not to have that, and why.

**How.** `routes_session_goals.rs`. This server does not run Paperclip Runner, so the answer is always "unsupported", with the reason for this agent. A goal that is sent is checked and then refused with the same reason (422). Nothing is kept and no migration is needed.

**Threats.** Somebody learns of a private task or another company's agent: the task is read as everywhere, and an agent of elsewhere counts as none.

**Decisions.**
- **QD-a** For an agent of Paperclip Runner the reason is one of our own, `runner_unavailable`, as the original would say that goals are available.
- **QD-b** When the runner comes, goals come with it, with their table of actions.

**Checks.** `routes_session_goals::tests`.
