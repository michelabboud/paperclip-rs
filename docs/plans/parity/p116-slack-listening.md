# P116 · Agents hear and answer in Slack

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p116-slack-listening`, from P115 · **Next** P117, actions, activity and delivering again (W5-07)

**What it is.** Somebody writes to the bot in Slack, the agent of the connection works on it, and its last word goes back to the thread. Until now such a message became a task with a comment, and nobody was woken.

**How.** `Store::take_slack_message` (`paperclip-db/src/chat_listening.rs`, migration `0191_chat_listening`) takes in a message in one transaction: who wrote it, the task, the comment. The job that sends messages (`services/chat_sending.rs`) first wakes the agents for what waits (`services/chat_listening.rs`), then writes down what came of the runs that ended, then sends.

| Who writes | What happens |
|---|---|
| a linked person who takes part in the company | a comment in their name, the agent is woken for them, a closed task is taken up again |
| a linked person who only looks, or left | nothing is taken in |
| somebody not linked, where guests may write | a marked comment, no work, and the thread is told once how to get linked |
| the same where they may not (the default for Slack) | nothing is taken in |
| a bot | nothing |

A direct chat counts when the connection allows them, a channel when it is on. A channel is on once the bot is named there, and stays off when somebody turned it off. A thread begins when the bot is named, and what follows in it needs no name.

| How the run ended | What the thread is told |
|---|---|
| it worked, and the agent left a comment | the last comment of that run, cleaned as everything that goes out |
| it asked something with a card | that there is a question, with a link |
| it worked and said nothing | that there is no response yet, with a link |
| it did not work, and is not tried again | that it stopped, with a link. When another run of the same chat follows, that one tells instead |

What the same person writes while a run waits goes to that run, so that it is answered once. While the connection rests, answers wait and go out when it works again.

**Threats.**
- A stranger in the workspace has the agent work with its rights: only linked people do. Their link, their membership, the place, the comment and the task are looked at when the message comes and again right before the agent is woken.
- Words of a stranger reach the agent as orders: they are only in the comment, which is marked, and in nothing else of the task. A task that a chat began is a conversation.
- An answer to something said in Paperclip gets to the chat: a comment there gets a run of its own and never joins one that a chat waits for.
- Something private gets out: only the last comment of a run that this chat asked for goes out. The agent is told that everybody in the channel reads it. What an agent without trust wrote does not go out.
- A message is lost or works twice: it is taken in whole or not at all, so that Slack can bring it again. It is known by its channel and time. Waking has a key, and the answer to a run is written once.
- The owner's wishes for writing become orders: they are quoted and named as wishes.

**Decisions.**
- **QG-a** (differs from TS) Guests start no work. TS starts it in an isolated sandbox and refuses where there is none, and this server has none. TS says so after each message, we say it once in a thread. A linked person can go on in the thread of a guest.
- **QG-b** (differs from TS) The answer is the last comment of the run. TS sends the text that the program ended with, which this server does not keep apart from the log. The agent is told so.
- **QG-c** (differs from TS) There is no "is queued" and "is working" in the thread, and no quick reply. It is quiet until the answer is there.
- **QG-d** Slack's marks for people, channels and links are turned into words, and the bot's own name is left out.
- **QG-e** (differs from TS) When a card is answered in Paperclip, the thread is not told what came of it. TS sends that too.
- **QG-f** (differs from TS) An answer in a thread that Slack brings before the message that began it is left out. TS keeps it for about a minute.
- **QG-g** (differs from TS) The rights of a person are looked at when their message is taken in and before a run is asked for, and not once more when that run begins.
- **QG-h** Titles and descriptions of older tasks from chats that are the words of guests are replaced by neutral ones. The words stay in the marked comment.

**Checks.** `services::chat_listening::tests`, `services::chat_sending::tests`, `routes_chat`, `routes_chat_foundation`, `routes_phase13_chat_decisions`, `phase13_store`.
