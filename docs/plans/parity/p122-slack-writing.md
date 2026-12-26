# P122 · Agents write in Slack

Status: landed 2026-12-26 (7e07922f). Written 2026-12-26. Mode: production. **Lane** `lane/p122-slack-writing`, from P121 · **Next** P124, what is done once a person approved it; then P125, files, canvases and lists

**What it is.** An agent with a Slack connection can post where it was asked to, change its own messages, react, pin, bookmark, set the topic and purpose of a channel, and open its direct chat with the person it works for. TS `services/connectors/slack-writes.ts`. The rules for tools of a company hold for all Slack tools from here on, also for those that read (QL-b).

**In three parts.**
1. P122 (this): the rules, and what needs no approval by itself: `slack_open_dm`, `slack_post_message`, `slack_update_message`, `slack_add_reaction`, `slack_remove_reaction`, `slack_add_pin`, `slack_remove_pin`, `slack_add_bookmark`, `slack_set_topic`, `slack_set_purpose`, and `slack_delivery`, which reads what became of one.
2. P124: `slack_delete_message`, `slack_remove_bookmark`, `slack_create_channel`, `slack_invite`. They need a yes first. This server files such requests, but does nothing once they are approved (`execute_approved_stub` files them as failed). That comes first there.
3. P125: `slack_file`, `slack_upload_file`, canvases and lists.

**How.**
- `services/slack_writing.rs` has the tools, beside those of `slack_reading.rs`. Each call of a Slack tool asks `decide_tool_access` first. Where the rules of the company ask for approval, it is refused until P124, and says so.
- What an agent writes is filed before it is sent (`chat_slack_writes`, migration 0196, without the text), with the key that the agent chose: sending, done, failed or uncertain. What was sending for five minutes is uncertain. The same key with the same words gives the same answer. With other words it is refused.
- Before it is filed all is looked at: the run, the person, the link, the connection, the channel and the rules.

**Threats.**
- Somebody has the agent post for them: the run has the rights of who asked last (P121), and that person has to see the channel themself.
- Something private gets out: what was read in a private channel or a direct chat (`chat_slack_sources`) goes back there or to the direct chat of the person who had it read, and nowhere else. That also counts for what the task that this one is a part of read, and all other parts of that. The channel that a task is about counts as read from the start. A direct chat that a task is about does not, as people ask there for something to be said elsewhere (as TS).
- It writes where nobody wants it: only in channels that are switched on for the connection, never in archived ones, and in direct chats only when they are allowed.
- Something is posted twice: Slack gets the key of the agent as `client_msg_id`. When it is not clear whether it arrived, it is not sent again. `slack_delivery` looks for it in Slack.
- It changes the words of others: only messages of this bot can be changed.
- Everybody is called: `<!channel>`, `<!here>`, `<!everyone>` and groups in the text are written so that they call nobody. TS lets them through.
- Links show what they should not: Slack does not unfold links and media, and a link whose words are another address shows its own.

**Decisions.**
- **QN-a** Runs that plan only do not write, as TS (`workMode` standard).
- **QN-b** A write that Slack refused for its speed can be tried again with the same key once the time is over. All other refusals are final for that key.

- **QN-c** (differs from TS) The connections of chats are in no catalog of tools here, so rules find these tools by name, risk (`read`, `write`), provider (`slack`), agent, project and task, and not by connection. That an agent has the connection is what lets it use them: no profile is needed for that. A profile that names one of them as left out holds. TS makes a catalog and a profile for each connection.
- **QN-d** (differs from TS) What is done is filed in its own table and in the activity of the connection, and not as invocations. P124 needs those for its approvals and brings them.
- **QN-e** (differs from TS) There is no state between filed and sending, so all is looked at once and not twice, right before.
- **QN-f** (differs from TS) When an agent posts its answer itself and then ends with the same words, both are in the chat. It is told not to. TS leaves out the second. In BACKLOG.

- **QN-g** (differs from TS) `slack_channels` files nothing. Else a task could write nowhere once it looked for a place. The names of private channels that the person is in can so get into what the agent writes, but nothing that was said there. A task about a channel is still not told of private ones.
- **QN-h** What was asked for before is answered from what is filed, before any rule is looked at.

**Checks.** Each threat has a test, against the Slack of `slack_app::tests`.
