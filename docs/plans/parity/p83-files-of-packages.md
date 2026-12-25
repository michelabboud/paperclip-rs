# P83 · Files and pictures of a package come along

Status: landed 2026-12-25 (812b734). Written 2026-12-25. Mode: production. **Lane** `lane/p83-files-of-packages`, from P82 · **Next** P84 (skills of a package, and which agent has which)

**What it is.** What is attached to the tasks of a package, the pictures in its texts and the logo of its company were left behind. Now they are kept here like files that somebody
uploads. TS: `importBundle` in `services/company-portability.ts`.

| Of a package | Becomes |
|---|---|
| Attachments (`attachments`, `blobs/`) | Attachments of the task, or of the comment they belong to |
| Results that are files (provider `paperclip`) | The result, which leads to the attachment of that name and size |
| Pictures in texts (`embeddedAssets`) | Pictures of the company. The texts show the new ones |
| The logo (`logoPath`) | The logo of a new company. One that is there keeps its own |

**Threats.** The package comes from somebody else.
- A picture or logo runs a script. SVG files are cleaned like those that are uploaded, and those that cannot be are left out. Sizes and pictures have the limits of uploads,
  and what is not one type of a file is none, as a browser would read a list of types as the last of them.
- A small package fills the disk, as many tasks name the same file. What is kept is at most twice the size of the package and 64 MB, and 20,000 files.
- Somebody keeps the server busy. A picture that is named often is looked at once, and results find their files by name.
- Somebody changed a file on the way. Each file in `blobs/` has to be what its name, a SHA-256, says. Else nothing is brought in.
- A result or text leads to a file of somebody else. Results only lead to what came with the same task, and pictures that did not come along keep their old address.
- Files stay on the disk that nothing knows of. They are kept just before the one change that writes the import, and taken away when it fails. When the server is killed or the
  database does not answer they stay, as with every upload.

**Parts.** `services/imported_files.rs`, `services/imported_tasks.rs`, db `imported_tasks.rs` and `new_companies.rs`, `routes_portability.rs`.

**Decisions.**
- **BD-a** The ids of tasks, comments and pictures are chosen before anything is written, so that texts and places on the disk can name them.
- **BD-b** A file that is missing, too large or of a wrong type leaves only that one out and says so. A blob that is not what its name says stops the import, as in the original.
- **BD-c** The same file is kept once for each place that needs it, so that deleting one never takes another away.
- **BD-d** When the disk refuses a file nothing is brought in, so that no task lacks what it had without anybody seeing it. The original goes on.

The preview tells of blobs that are damaged. Which files are too large, missing or of a wrong type is only said after the import.

**Checks.** In `imported_files.rs`, and `files_and_pictures_come_along` in `routes_company_import.rs`.
