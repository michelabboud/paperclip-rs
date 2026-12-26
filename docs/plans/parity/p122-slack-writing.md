# P122 · Agents write in Slack

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p122-slack-writing`, from P121 · **Next** P124, what is done once a person approved it; then P125, files, canvases and lists

**What it is.** An agent with a Slack connection can post where it was asked to, change its own messages, react, pin, bookmark, set the topic and purpose of a channel, and open its direct chat with the person it works for. TS `services/connectors/slack-writes.ts`. The rules for tools of a company hold for all Slack tools from here on, also for those that read (QL-b).

**In three parts.**
1. P122 (this): the rules, and what needs no approval by itself: `slack_open_dm`, `slack_post_message`, `slack_update_message`, `slack_add_reaction`, `slack_remove_reaction`, `slack_add_pin`, `slack_remove_pin`, `slack_add_bookmark`, `slack_set_topic`, `slack_set_purpose`, and `slack_delivery`, which reads what became of one.
2. P124: `slack_delete_message`, `slack_remove_bookmark`, `slack_create_channel`, `slack_invite`. They need a yes first. This server files such requests, but does nothing once they are approved (`execute_approved_stub` files them as failed). That comes first there.
3. P125: `slack_file`, `slack_upload_file`, canvases and lists.

**How.**
- Each Slack tool is an entry in the catalog of the connection, with a profile that lets the agent of the connection use them, as TS `slack-catalog.ts`. They are made once. What a person takes away stays away.
- A call asks `decide_tool_access`, is filed as an invocation, and only then goes on. Where the rules of the company ask for approval, it is refused until P124, and says so.
- What an agent writes is filed before it is sent, with the key that the agent chose: received, processing, processed, failed or uncertain. The same key with the same words gives the same answer. With other words it is refused.
- Before it is sent all is looked at again: the run, the person, the link, the connection, the channel and the rules.

**Threats.**
- Somebody has the agent post for them: the run has the rights of who asked last (P121), and that person has to see the channel themself.
- Something private gets out: what was read in a private channel or a direct chat (`chat_slack_sources`) goes back there or to the direct chat of the person who had it read, and nowhere else. The channel that a task is about counts as read from the start.
- It writes where nobody wants it: only in channels that are switched on for the connection, never in archived ones, and in direct chats only when they are allowed.
- Something is posted twice: Slack gets the key of the agent as `client_msg_id`. When it is not clear whether it arrived, it is not sent again. `slack_delivery` looks for it in Slack.
- It changes the words of others: only messages of this bot can be changed.
- Everybody is called: `<!channel>`, `<!here>` and `<!everyone>` in the text are written so that they call nobody, unless the agents' tests of P115 show that this is done already.
- Links show what they should not: Slack does not unfold links and media.

**Decisions.**
- **QN-a** Runs that plan only do not write, as TS (`workMode` standard).
- **QN-b** A write that Slack refused for its speed can be tried again with the same key once the time is over. All other refusals are final for that key.

**Checks.** Each threat has a test, against the Slack of `slack_app::tests`.
