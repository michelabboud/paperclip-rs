# Plan: know which person each agent run works for

Status: **draft, waiting for the owner's approval.** Written 2026-12-13.
Dev mode: none recorded for this repository; the plan assumes production.

## Problem

`heartbeat_runs.responsible_user_id` exists and is never filled, so every run acts for "unknown". Users' own secrets
cannot reach a run, an agent cannot vouch for a join, and the history does not show on whose behalf an agent acted.

Filling the column is not a small fix. A development lane examined it on 2026-12-13 and stopped, for two reasons:

1. Upstream decides the person from stored records that this port does not have: one identity record per run
   (`run_identity_contexts`), its links from interactions, and the routine revision a run was started from
   (`routine_revisions`).
2. Features already here read the column and would grant more as soon as it is filled. Some would grant more than
   upstream does.

## Proposal

| Step | Result | Depends on |
|---|---|---|
| 1. Align the readers | Every feature that reads the run's person follows upstream's rule and checks current membership, before any run has one | none |
| 2. Store the identity | New table for run identities, linked from runs and interactions; who requested each wake is kept | 1 |
| 3. Decide the person | One function, in the enqueue and claim transactions, with upstream's order (below) | 2 |
| 4. Routines | Keep the revision a routine run started from, and use its person | 3 |

Step 1, reader by reader:

- **Agent join approval and key claim:** the run's person is not recorded as the approver. Upstream records only an
  approving user and otherwise falls back to the person who asked to join.
- **Users' secrets in a run, and secret proposals:** check that the person is still an active member, and apply
  upstream's limits for low-trust agents.
- **Conversation comments:** read through the issue's own access rule.
- **Skills:** confirm that the agent's and the person's rights are both required.

Upstream's order in step 3, shortened: the person who started the run by hand; the last person who commented among the
comments that woke it; the run it retries or continues; the routine's person; the issue's responsible person, then its
parent's; the company's default person, then its oldest active owner, then its oldest active member. The issue's
empty responsible person is filled from the result and never overwritten.

## Threat sketch

- **An agent picks its person** through a request body, wake payload or context: only the authenticated caller and stored
  company rows count.
- **An agent borrows a person** by waking another agent, reassigning an issue or editing it: limited to what upstream
  allows, with a test for each path.
- **A person leaves the company:** membership is checked when the run is stamped and again whenever it is used.
- **The last fallback names an owner** who did not ask for the run: that gives a run an owner's identity, so step 1 must
  be released first.

## Not included

Connection handoffs (GitHub sign-ins have their own plan) and filling old runs.

## Decision for the owner

1. **Recommended: all four steps, in order.** It matches upstream, and each step can be released alone.
2. **Step 1 only.** Closes the differences and leaves runs without a person.
3. **Postpone.** Nothing is exposed today, because the column is always empty. Those features stay unusable for runs.

Steps 1 to 3 change who can see or do what, so each gets a separate deep review. One development lane, one step at a time.
