# P124 · What a person approved is done

Status: landed 2026-12-26 (7e07922f). Written 2026-12-26. Mode: production. **Lane** `lane/p124-approved-actions`, from P122 · **Next** P125, Slack files, canvases and lists; then tool servers from outside through the gateway

**What it is.** An agent that needs a yes for something gets a card on its task. Until now nothing came of the yes: the request was filed as failed, the card on the task could not be answered at all, and the agent was never woken. Now it is done, the card says what came of it, and the agent hears that. TS `tool-gateway.ts` (`executeApprovedAgentInvocation`, `approveActionRequest`) and `tool-action-delivery.ts`.

**In it.**
- `services/approved_actions.rs`: does what was approved, once; files it on the call, the request and the card; wakes the agent. Every 15 seconds it looks for what was left when the server stopped, and for agents that could not be woken before.
- `services/slack_approvals.rs`: the card for something in Slack. Rules of the company that ask for approval now hold for all Slack tools that change something, and `slack_delete_message`, `slack_remove_bookmark`, `slack_create_channel` and `slack_invite` always need a yes.
- `POST /issues/:id/interactions/:id/accept` and `/reject` take the cards of tools.
- What a run is told of an answered card says what to do about it, for up to eight cards.

**Threats.**
- Something is done that nobody approved: only what was signed with the request is done, and only while the request is `approved`. One who declines and one who approves at the same moment: the first counts.
- Something is done twice: a request is claimed before it is begun. When the server stops in between it is filed as uncertain and not done again. In Slack the key of the agent counts besides (P122).
- An old yes does what is not allowed any more: the person it is for, their Slack account, the connection, the agent of the task, the channel, what the task read in private, the rules and the task being open are all looked at again right before.
- The card misleads: it is written by the server from what will be sent, with the whole text in a fence, the name of the channel and the people, and the message or bookmark that goes. What looks like a secret is left out, and says so.
- The card shows what is private: a message from a private channel is on it only where the agent could have read it for that task, and then counts as read there.
- What a tool answers gives orders: the agent is told that it is data.

**Decisions.**
- **QO-a** To read in Slack cannot be approved: what is read would stand on a card for all who read the task. Such rules refuse it, as before. TS lets it through.
- **QO-b** Permission for a Slack action cannot be remembered. Rules for tools do that. The rule that TS makes from it names a connection, which these have not (QN-c).
- **QO-c** What failed or was declined needs a new key. The same words while a card still waits lead to that card and make no second one.
- **QO-d** A run that is started for an answer works for whoever gave it, as for all other cards. When that is not who asked before, it has no Slack until that person says something (P121).
- **QO-e** The agent is woken once its run is over and no card of its task waits any more (TS). What is older than three days is not told, but stands on the card.
- **QO-f** Tools of plugins are not run outside of the run that asked, as in TS. The card says so.
- **QO-g** Tools of servers outside still fail, as this gateway cannot reach any yet. The card says so. In BACKLOG.
- **QO-h** Requests do not run out by themselves, and are not taken back when their task is closed. They cannot be approved then.

**Checks.** Each threat has a test against the Slack of `slack_app::tests`.

## After the review

- A card counts for a request only when it is the one that was made for it. `toolAction` and `secretProposal` are refused on every card that somebody makes, not only on a plain confirmation.
- While work on a task is paused, what came of its approvals is kept and told after the pause. After more than three days it only stands on the card.
- What a person decided is written on the request, the call and the card at once. A request that nobody can approve any more takes its card with it.
- What breaks off with an error of the server is called uncertain, as it may be done.
- The card names the connection and the person, shows titles, links and topics whole and as they are sent, leaves out what seems secret, and hides names and bookmarks of a private channel that may not be told on the task. The answers of the API do not give out the signed arguments.
- Left for later: see BACKLOG (approval by the tools page does not look at whom a card is for).
