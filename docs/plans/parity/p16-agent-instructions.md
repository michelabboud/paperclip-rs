# P16 Agent instruction files

Status: running, 2026-12-25. Twelve operations: `GET`, `PATCH /agents/:id/instructions-bundle`, `GET`, `PUT`, `DELETE
…/file`, `GET …/candidates`, `POST …/candidates/:runId/resolve`, `GET …/diff`, `GET …/history`,
`GET …/revision/:revisionId`, `POST …/restore`, `PATCH /agents/:id/instructions-path`. TS: `routes/agents.ts`
5321-5700, `agent-instructions.ts`, `agent-instruction-files.ts`, `agent-instruction-revisions.ts`,
`agent-instruction-authorization.ts`, `agent-file-store.ts`, `agent-instruction-working-copies.ts`. Follows P15, comes
before W4-19.

What it is: each agent has a folder of files on the server, with one entry file (`AGENTS.md`) that its runs are told.
An administrator can let an agent use a folder of the host instead ("external").

Nothing of this is here yet. No run reads an instruction file, so the routes alone would be a page without effect.
Step 3 is therefore part of this plan.

## Threat sketch

- An agent puts a link into its folder, or swaps a folder for one, and the server reads or writes elsewhere with it:
  the key of the secrets, files of another company. Each part of a path is opened from the one before it and links are
  refused, so there is no moment between looking and opening.
- Somebody without the right to it names a folder of the host and reads it on the page, or has a run read it out.
  Every way settings get in is held to the same rule: a change, a new agent, a hire, an import, going back.
- Two people, or a person and a run, overwrite each other. A change names what it was made from.
- Files fill the disk. There are limits to one file, to a folder and to how many there are.

## Steps

1. **Read.** The folder opened safely; what the settings say made into a state; `GET` of the bundle and of a file with
   download; who may name a folder of the host, at every way in; `PATCH …/instructions-path` and `PATCH
   …/instructions-bundle`.
2. **Write.** `PUT`, rename, `DELETE`, history, one revision, differences, restore.
3. **Use.** Runs are told their instructions and where the files are; new agents get a first file.
4. **Copies of runs.** A run gets a folder of its own to change (`AGENT_HOME`), what it changed is saved when it ends,
   and what could not be saved is listed and settled (`candidates`).

## Decisions

- **I-1. The folder is what counts, and the feed is the history**, as TS does now. TS keeps tables with older contents
  for installations that had them. Here none did, so there are no such tables: a revision is an entry of the feed, and
  its content can be read while it is still what the file has.
- **I-2. The folder is `<server folder>/companies/<company>/agents/<agent>/instructions`**, as in TS, for the server's
  user alone.
- **I-3. Files on this server only.** Keeping them in object storage (TS `PAPERCLIP_DURABLE_AGENT_FILES`) belongs to
  running several servers, which the port does not do.
- **I-4. A folder of the host is for administrators**, to name, to read and to change, as in TS.
- **I-5. Limits as in TS**: 1 MiB for what is edited, 256 MiB for one file, 2 GiB and 100 000 entries for a folder.
- **I-6. The server tells runs their instructions, not each adapter.** They come before the prompt, for every adapter
  that TS gives them to. TS gives Claude its instructions as a system prompt; here they are part of the prompt, which
  goes through stdin and does not show in the list of processes. Instructions over 96 KiB are named, not told, as some
  commands take the prompt as an argument, which has a limit.
- **I-7. A new agent's files are written before the agent is saved**, under an id chosen before, so that its settings
  are right from the start. TS saves the agent, writes the files and changes the settings.
- **I-8. A run works in a copy of the agent's files** (`AGENT_HOME`), as in TS, and what it changed is saved before the
  run counts as over, so that the next one begins with it. Of two runs that change the same file the later one wins.
  Instructions are different: when somebody changed them meanwhile, the run's text is kept as a candidate for a person
  to settle, and the rest is saved. In TS the run overwrites them. A file that a run removed stays when somebody else
  changed it meanwhile.
- **I-9. What could not be saved stays known.** When whom the run worked for may not change the agent, the text of the
  instructions is kept as a candidate too. When the disk fails, the copy is left for
  seven days and the run says where. When the server stops while it saves, it goes on later, and leaves alone what
  somebody saved on top meanwhile.
