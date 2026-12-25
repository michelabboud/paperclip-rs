# W4-16 Status cards

Status: built on `lane/w4-16-status-cards`, waiting for tests and review, written 2026-12-25. Eight writing operations, and the four reads of W4-11 and W4-12, whose briefs stay the
contract for what they answer. TS: `routes/status-cards.ts`, `services/status-cards.ts` and
`services/status-card-*.ts`. Follows W4-28.

What it is: somebody writes in plain words what they want to follow, and gets a card with a short text on how it
stands. The Summarizer, or an agent chosen for the card, first turns the words into saved searches and then writes the
text. The card is written again by hand, at an interval, or when the tasks that it watches change. All of it is off
until an administrator turns on `enableStatusCards`.

## Threat sketch

- A card tells people of tasks they may not read. The server looks for the tasks of a card as somebody who may read
  only what is open to the whole company. What became private since then hides the texts that were written with it.
- An agent makes cards without end, or changes those of others. It has at most twenty, and only its own.
- Another agent, or an earlier run, writes the searches or the text. Only the agent of the task that the card waits for
  may, from the run that works on it.
- A prompt or a title gives the writing agent orders. Both are handed over marked as data, as in TS.
- A card that writes itself again costs money. The cap on tokens per day, the most updates per hour, the wait after a
  change and the hours of the day hold before a task is made.

## Steps

1. **Rules.** When a card is due, what changed, whether to patch or to write anew: functions without a database.
2. **Cards.** Tables, making, changing, archiving and deleting one, the four reads, the trial run of the searches.
3. **Writing.** Asking for searches and texts, saving them, and noticing a task that ended without either.
4. **By itself.** The interval and the changes. Deep review over steps 2 to 4.

## Decisions

- **C-1. A card watches open tasks only.** In TS the server searches with every right, puts what it finds in a task that
  the company can read, and hides the text later from those who may read less.
- **C-2. Each version keeps the tasks it was written from.** It is hidden from whoever may not read one of them now. A
  deleted one does not count, as it was open when the version was written.
- **C-3. The task, the claim, the entry in the history and the wake-up are saved together.** TS saves them one by one
  and cleans up after a failure. A new card without a working agent is refused, and none is left behind, as in TS.
- **C-4. A change is noticed by looking, not by a message from each place that changes a task.** TS sends one from
  about forty places. A reactive card is looked at when a task or a comment of the company changed since the last time,
  at most every minute, and every five minutes in any case, for what drops out by its age or is deleted.
- **C-5. A task that ended is noticed when the card is read and before it is used.** TS does it where the task changes.
- **C-6. The reason of a failure does not name the task.** In TS it has its title.
- **C-7. The tie between a card and its task, and what the task is for, are kept in the database**, not read back from
  the description of the task, which people can edit.
- **C-8. What a card costs is read from what its tasks cost**, also those that failed. TS copies it once, when the text
  is saved, and before the run has ended.
- **C-9. The number of watched tasks is that of the last text**, not of a new search each time that the page is opened.
- **C-10. Labels are left out of what the agent is told about searches**, as the search of the port has none yet.
- **C-11. A task that writes a card or a summary is readable while somebody works on it**, and for administrators
  after that. It holds what the writer was told and read, some of which can be closed later. In TS it stays open.
  As long as its run waits, for a paused agent for instance, it is readable. A reason that the agent leaves on it for not
  writing is there for administrators.
- **C-12. A text that is written anew does not get the last one**, only a patch does. What was in it would tie the new
  one to tasks that left long ago. A task that left the list because it was closed is not named to the writer.
- **C-13. A card that keeps itself written tries again after a failure**: after 5, 20, 80 and 320 minutes, then no more
  until somebody asks. In TS a failure stops it at once.
- **C-14. Whoever asks for a text by hand gets it, whatever the caps say**, as in TS. For an agent that holds for its
  own cards only.
