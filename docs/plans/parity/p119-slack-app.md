# P119 · Paperclip makes the Slack app of an agent

Status: landed 2026-12-26 (c63cd09). Written 2026-12-26. Mode: production. **Lane** `lane/p119-slack-app`, from P118 · **Next** P120, a test message from Paperclip (rest of W5-09)

**What it is.** Until now somebody had to make an app in Slack by hand, copy its settings and bring back two secrets. Now they paste a configuration token of Slack once, press install, and agree in Slack. The connection is ready then, whoever installed it is linked to their account here, and the bot says hello to them.

**How.**
- `POST /chat-endpoints/:id/slack/registration` checks the description of the app with Slack, has it made, keeps its secrets encrypted and tells it where to send events. `/slack/install` gives the address in Slack, `GET /chat-slack/oauth/callback` is where people come back to, and `/slack/resume` goes on with what is installed. The code is in `services/slack_app.rs` and `routes_chat_slack_app.rs`.
- How far it got is in `chat_slack_apps` (migration 0193, `paperclip-db/src/chat_slack_app.rs`), one row for each connection. Every step is saved before the next one is asked for.
- A connection shows it under `setup` (`slackSetupMethod`, `slackApp`, `slackRegistration`, `slackAccount`).
- The job that sends messages also sends the two greetings: one when the account is linked, one when Slack reaches this server.

**Threats.**
- Somebody has another person's installation end in their connection, or the other way round: the way back is good for one use and ten minutes, only for the same person in the same session of a browser, who still has to manage connections. A key is not enough for it (TS takes one), because the link to their account stays.
- Slack, or somebody between, gives a token of another app or workspace: app, workspace, bot, kind of token and permissions are compared with what was made before anything is kept, and the token is asked once more whose it is.
- Secrets show up: the configuration token is never stored, the others are stored encrypted, none is shown or logged, and what Slack answers is only told as one of our own codes. Answers are not cached, and no address goes on to other sites.
- Two apps are made: only one attempt can be open. When Slack did not say clearly that it refused, somebody has to look in Slack and say that there is none. What was begun goes on to its end when the browser is closed.
- An app that is given up, or comes too late, changes the connection of another one: its secrets are only kept while the connection still waits for it, and the connection no longer uses them afterwards (the row of its signing secret stays, encrypted). Whether Slack reaches us is asked again for the next one.
- An installer is linked to somebody else's account: a link that another person has, or that was taken away, stays as it is.

**Decisions.**
- **QJ-a** (differs from TS) The app is described without events first, and they are added when its secret is saved. Slack asks at our address at once whether it is ours, which can only be answered with that secret. When only this last step fails, the same app is finished later with a new token.
- **QJ-b** Connections from before count as made by hand. New ones for Slack are `automatic` unless said otherwise. `managed` answers 403 until W5-10.
- **QJ-c** (differs from TS) The picture of the agent is not set for the app: it would have to be drawn as PNG, for which there is nothing here yet. In BACKLOG.
- **QJ-d** (differs from TS) Agents cannot do this. They have no browser to agree in Slack with.
- **QJ-e** Who works at the server itself without an account gets the connection, but no link and no greeting, as there is nobody to link.
- **QJ-f** A greeting that may have gone out is not sent again.
- **QJ-g** From the review of P118: making, setting up, changing and finishing a connection now asks people for the right to manage connections everywhere, as in TS. The agent of a connection still can. A test that was overtaken by a reconnect says so with its code.

**Checks.** `services::slack_app::tests` with a stand-in for Slack, `routes_chat_activity::tests`, `routes_chat`, `routes_chat_lifecycle`. A real workspace was not tried; that is in BACKLOG with the one of P115.
