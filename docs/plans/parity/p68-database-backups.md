# P68 · Backups of the database

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. W2-53 of wave 2. TS: `routes/instance-database-backups.ts`, `services/database-backup-owner.ts`,
`services/database-backup-work.ts`, `services/database-backup-health.ts`, `packages/db/src/backup-lib.ts`.

**Goal.** The server copies its database by itself and when an administrator asks, removes old copies as the settings say, and tells in `/api/health` when
there is none. Until now `backupRetention` was a setting that did nothing.

**Threat sketch.** Who: another user of the computer, somebody without an account, and the feature itself. Through: the files, `/api/health`, and the disk.
They must not read a copy, learn where it is, fill the disk so that the database stops, or lose a file that is no copy.

**How.** `VACUUM INTO` writes a copy of one moment while others go on. It is checked (`PRAGMA quick_check`, and that it has the id of this database, as an empty file passes the first), compressed beside its place, saved to the disk,
and read once more. An empty file takes its name before it does, so that it never takes the place of another. `docs/guides/database-backups.md` tells how to go back to one.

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
- **BK-i** Each database has an id (migration 0173) that is in the names of its copies. Several servers can use one folder, and a database that is new, as the
  disk of the old one was not there, does not have the copies of that removed. In TS all in the folder count as one's own. A database that was duplicated
  has the same id.
- **BK-j** When a copy was made is in its name and not the time of the file, which changes when it is moved. One that is from later than now says nothing,
  and none is made sooner than the interval says by a clock that does not jump.
- **BK-k** Three days with copies keep one whatever the settings say. TS has no such floor.
- **BK-l** Weeks begin by UTC (TS: local time). `/api/health` looks at most every 10 seconds, waits 3 seconds for the disk, and also sees the alert file in
  `health/` beside the folder when others are named.

**Not here.** Copies before the server sleeps (`idle`), as it does not sleep. A command to go back to one.

**Checks.** Tests in `services/database_backups.rs` and `config.rs`. Reviewed three times: the first found that a wrong clock filled the disk and that one
start with a wrong database could remove all copies, the second that two databases could have the same id.
