# W2-10 Files of workspaces

Status: landed 2026-12-25 (f4317a3), written 2026-12-25. Follows W2-09. TS: `routes/file-resources.ts`,
`services/workspace-file-resources.ts`.

## Goal

A person who reads a task can look at the files it is worked on with: list a folder, search, see what was changed last or
since the last commit, read a file and download it. A text that names many files asks at once which of them can be opened.

## Threats

- The files of a workspace were written by agents. A link in it could lead to any file of the server's user, and could be
  put there between the look and the read.
- A task is read by more people than the project it is in, or than its parent: whoever reads the one does not get the
  folder of the other.
- Folders hold secrets: `.env`, keys, logins of tools. They are shown to nobody, whatever name a link gives them.
- A page or a picture from a workspace must not run in the page of the server.
- A big folder, or many requests, must not keep the server busy.
- Git runs in a folder whose settings an agent may write.

## Steps

1. `workspace_files.rs` in the database crate: the folders of a task and of projects that somebody may read.
2. `services/workspace_files.rs`: paths, what is hidden, opening without links, lists.
3. `git_changes.rs` in the adapters crate: which files were changed.
4. `routes_workspace_files.rs`: `list`, `resolve`, `content`, `availability` under `/issues/:ref/file-resources`, with
   limits, and a line in the activity log for each look.

## What differs from TS

- **WF-a** A file is opened part by part without links along the path that was judged, and with more than one name on the
  disk (a hard link) it is refused.
- **WF-b** A workspace of a project that the reader does not see, or of another company, is answered as one that is not
  there (404).
- **WF-c** A folder that was made for the parent of a task is only for who may read the parent.
- **WF-d** A download has at most 256 MB, as every file that is opened this way.
- **WF-e** Changed files are also listed when the workspace is a part of a repository. Submodules are left out. Whatever
  goes wrong in git is `changed_unavailable`.
- **WF-f** That an agent was refused is noted when it named the task by its id, not by its name. A task that is not found
  is noted nowhere.
- **WF-g** Lists are in the order of the names in lower case, not of a language.
- **WF-h** Workspaces on other hosts are described and not read. TS reads some of them (`createRemoteWorkspaceFiles`);
  that is in the backlog.
- **WF-i** Whoever reads a task reads what is noted of it. So a name, path, size or type is noted only for the folder of
  the task itself, and a path that was refused by itself, as `../a` or `.env` with no workspace named. Of all else the ids are noted.
- **WF-j** All active workspaces of a task and of its parent count, not two at most. A folder that is swapped for a link
  while it is listed gives nothing.
- **WF-k** What is missing or unknown in a request is always 422 with a code.
- **WF-l** A workspace whose folder is gone does not count as none: its lists say `workspace_unavailable`, and a file is
  looked for in the other projects too.
- The folder of a workspace itself may be a link, as in TS: who may move it chooses what is shown.

Tests: `routes_workspace_files.rs`, `services/workspace_files.rs`, `git_changes.rs`.
