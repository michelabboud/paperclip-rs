# P68 · Backups of the database

Status: running. Written 2026-12-25. Mode: production. W2-53 of wave 2. TS: `routes/instance-database-backups.ts`, `services/database-backup-owner.ts`,
`services/database-backup-work.ts`, `services/database-backup-health.ts`, `packages/db/src/backup-lib.ts`.

**Goal.** The server copies its database by itself and when an administrator asks, removes old copies as the settings say, and tells in `/api/health` when
there is none. Until now `backupRetention` was a setting that did nothing.

**Threat sketch.** Who: another user of the computer, somebody without an account, and the feature itself. Through: the files, `/api/health`, and the disk.
They must not read a copy, learn where it is, fill the disk so that the database stops, or lose a file that is no copy.

**How.** `VACUUM INTO` writes a copy of one moment while others go on. It is checked (`PRAGMA quick_check`), compressed beside its place, saved to the disk,
and then gets its name by a hard link, which takes no other's place. `docs/guides/database-backups.md` tells how to go back to one.

**Decisions.**
- **BK-a** Copies end in `.sqlite.gz`, and only those are removed. The original's end in `.sql.gz` and can be in the same folder.
- **BK-b** A copy is made when the last one in the folder is old enough, also right after the start. In TS the time begins anew with each start, so a server
  that often starts makes none.
- **BK-c** Each is read once before it counts. In TS only those before the server sleeps are.
- **BK-d** None is made where it could fill the disk.
- **BK-e** `/api/health` tells everybody whether something is wrong, and nobody where the copies are. Who runs the server learns that from the answer to
  a copy and from the log.
- **BK-f** PostgreSQL is not copied, and is told so (501). TS uses `pg_dump`.
- **BK-g** In a cloud where the platform makes copies, none are made here at all.
- **BK-h** The parts that a stopped server left are removed after a day.

**Not here.** Copies before the server sleeps (`idle`), as it does not sleep. A command to go back to one.

**Checks.** Tests in `services/database_backups.rs` and `config.rs`.
