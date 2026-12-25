# W4-36, W4-37, W4-31 Workflow templates, inbox rules for agents, managed agent profiles

Status: built on `lane/w4-36-templates-inbox-profiles`, waiting for tests and review, written 2026-12-25. With the reads
of W4-03, W4-02 and W4-07, whose briefs stay the contract for what they answer. Three small features in one batch, as
none depends on another. TS: `routes/workflows.ts`, `routes/inbox-agent-policy.ts`, `routes/managed-agent-profiles.ts`
with their services, and `inbox:manage` in `services/authorization.ts`.

What they are: templates with a name and a text for work on cases; what a person says about agents that tidy their
inbox; and the Claude agents that a company set up at Anthropic, with the secret that has their API key.

## Threat sketch

- An agent puts away tasks in the inbox of somebody who did not agree. It needs to work for that person, or their saved
  policy, or a grant of an administrator. That nobody saved a policy is no consent for the agents of others.
- Work that is not trusted writes a template that other agents then follow. It needs standard trust, and a run that was
  not cancelled.
- A profile names a secret of another company, or its text holds a key. The secret has to be a live one of the company,
  and values that look like credentials are refused.
- Somebody changes what a profile was qualified for. The qualified revision is compared when it is saved, in the same
  transaction.

## Decisions

- **T-1. Agents can put tasks away in an inbox.** The port refused all of them until now, as it had no rule for it. The
  history names the agent and why it was let in.
- **T-2. A grant with limits that mean nothing for an inbox lets nobody in.** TS ignores limits it does not know.
- **T-3. The secret of a profile cannot be deleted while the profile names it.** The answer says which one it is. In TS
  the database refuses, and the answer is an internal error.
- **T-4. A second profile for the same version and environment of an agent is a conflict**, not an internal error.
- **T-5. Profiles are only kept here.** Nothing runs an agent through one yet, as this port has no adapter for it. The
  same holds for the templates and cases: handing over a case along a workflow is not ported.
- **T-6. Input of profiles is stricter than in TS.** Nothing in place of `defaultModel` or `defaultMaxListCostUsd`, a cost
  as a text, and unknown fields are refused with 422.
- **T-7. The entries on inboxes say who allowed it, not how the person was found.** TS adds `targetResolvedFrom`.
