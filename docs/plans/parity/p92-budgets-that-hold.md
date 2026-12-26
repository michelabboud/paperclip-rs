# P92 · Budgets that hold

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p92-budgets-that-hold`, from P91 · **Next** P93: stop what already works when a budget is used up, and go on with it after a raise

**What it is.** A company, an agent and a project can each have a budget, for a month or for all time. Until now they were saved, but only the monthly one of the company was kept for all runs, and that of an
agent for its timer. One on a project did nothing. Nobody was warned, raising a budget did not let anybody go on, and several runs at once could each start on the same last dollar. TS: `services/budgets.ts`,
`budget-exposure.ts`, `budget-reservations.ts`.

**How.** One place in the database says what a budget allows (`paperclip-db/src/budgets.rs`): the money booked in its window, and what is held for runs that are not booked yet.
1. *Admission.* A run that begins is looked at in one step with the money that is held for it, for the company, its agent and the project of its task. At a hard stop it is cancelled (`budget_exceeded`).
   When only what others hold is in the way, it waits and tries again after 1, 2, 5, then 10 minutes,
   or as soon as somebody gives money back.
2. *Holding.* `reservationCents` of a budget is held while a run works. The booking of the run ends it; one that used nothing frees it.
3. *Judging.* After each booked run, each cost that is sent in, each change of a budget and once a minute: at `warnPercent` there is a warning, at the limit a hard stop with an approval, and its agent is paused. When the month is over or the
   budget is raised, both are resolved and the agent goes on.
4. *The pages.* Overview, budgets and incidents have the names of the original beside those from before. An incident is answered with `raise_budget_and_resume` or `keep_paused`.

**Threats.**
- Runs at once pass a limit together. Looking and holding are one write transaction.
- Money stays held for ever, so that nothing runs any more. What is held counts only while its run works or waits to be booked, and leftovers are freed each minute.
- An agent, or somebody of another company, raises a budget. Only the board of the company may, and what a budget is for has to be of that company.
- A pause that somebody made by hand is lifted. Only pauses with the reason `budget` are.
- An update stops a company that worked. See BL-c and BL-d.

**Decisions.**
- **BL-a** (differs from TS) A company or a project at its limit is not marked as paused; that is worked out from its budgets each time. TS marks it, and a mark can be left behind. `paused` in the answers says the same.
- **BL-b** (differs from TS) A run waits when only what others hold is in the way. TS cancels it.
- **BL-c** The two names for a month (`month`, `calendar_month_utc`) become one. Where both were set, the one set last counts, as before; the other stays in the table as `replaced`. The limit that stood at a company stopped all
  its runs, so it still does, unless a budget that stops work is lower. A limit that only stood at a company or an agent becomes a budget. So the limit of an agent now holds for all its runs, not only for those of its timer.
- **BL-d** Usage without a price stops a scope, unless its budget allows it (`unpricedUsagePolicy`), as in TS. Budgets from before this change allow it, as nobody could say so until now. The first run that goes on with
  a session from before P90 does not count for it.
- **BL-e** A budget of 0 is none, as in TS.
- **BL-f** (differs from TS) The approval of a budget that was used up cannot simply be approved, as nobody says there how much more; it is refused with a hint. Rejecting it is the same as `keep_paused`. In TS both leave
  the budget as it is, with its question gone.

**Known limits.** What a run costs is not known while it works, only what is held for it. Runs that already work go on at a hard stop, and what was cancelled is not begun again by itself; both are P93. Browser use is
not here yet. A cost of something else than a run (a summary, a decision) leads to a warning or a pause within a minute, though nothing begins past a limit until then. The name of a project that a person may not see is
hidden from them on the budget page, but that it has a budget is not.

**Checks.** `routes_budgets.rs`, `services/agent_timers.rs`, `services/run_costs.rs`, `paperclip-db/src/budgets.rs` (also the change of what was set before).
