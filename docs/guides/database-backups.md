# Backups of the database

The server copies its SQLite database by itself, once an hour by default, into
`<PAPERCLIP_HOME>/instances/<instance>/data/backups`. A copy is taken at one
moment while others go on working, is read once from front to back, and is
compressed: `paperclip-<database>-YYYYMMDD-HHMMSS.sqlite.gz`, in UTC. Only the
user of the server can read it. `<database>` is an id that is in the database
itself, so that several servers can use one folder, each for its own copies.
**A server that was set up from a copy of another has the same id, and needs a
folder of its own.**

**It holds everything that the database has**, among it secrets in their
encrypted form. **The key for those is not in it, and without the key they are
lost**: it is `PAPERCLIP_SECRETS_MASTER_KEY`, or the file
`<PAPERCLIP_HOME>/secrets/master.key`. That is not in the folder of the
instance. Keep it somewhere else, too, and with it
`<PAPERCLIP_HOME>/secrets/decision-signing.key`, with which decisions are
signed. Uploaded files and the folders of agents are not in a copy either.

## Settings

| Variable | Default | |
| --- | --- | --- |
| `PAPERCLIP_DB_BACKUP_ENABLED` | `true` | Anything but `true` turns it off |
| `PAPERCLIP_DB_BACKUP_INTERVAL_MINUTES` | `60` | |
| `PAPERCLIP_DB_BACKUP_DIR` | see above | Best on another disk |
| `PAPERCLIP_DB_BACKUP_MAX_AGE_HOURS` | twice the interval, at least 26 | From then on `/api/health` warns |
| `PAPERCLIP_DB_BACKUP_ALERT_FILE` | | A file that, when it is there, makes `/api/health` warn |

Without them, `database.backup` of the configuration file counts. How long
copies are kept is in the general settings of the instance
(`backupRetention`): all of the last days, then the last one of each week, then
of each month. The last copies of the three newest days with any stay in any
case, also when the clock was wrong or the server was off for months. Only
copies of this very database are ever removed.

A copy is not made when less is free on the disk than twice the size of the
database and 256 MB. None is made in a folder that every user can write to, as
one of them could read the database there. Let only groups write to it that may.
Some disks (exFAT, those of Windows) say that of every folder: mount them with
`umask=077` and as the user of the server.

A server that is stopped while it makes a copy ends when the step it is at is
done. What it leaves (`.paperclip-copy-…`) is removed a day later.

To make one now, as an administrator of the instance:
`POST /api/instance/database-backups`.

## Going back to one

The database is `<PAPERCLIP_HOME>/data/paperclip.db`, or where `DATABASE_URL`
says. Do this as the user of the server, who has to own the file.

1. `gunzip -t paperclip-….sqlite.gz` says nothing when the copy is whole.
2. Stop the server.
3. Put the database away, with what belongs to it: `paperclip.db`,
   `paperclip.db-wal` and `paperclip.db-shm`. A new database must not find an
   old `-wal` beside it.
4. `umask 077`, then `gunzip -c paperclip-….sqlite.gz > paperclip.db`
5. On another computer, put `master.key` back, or set the variable, **before the
   server starts for the first time**. It makes a new key when there is none,
   and cannot read the secrets with that.
6. Start the server.

## PostgreSQL

This server does not copy it, and says so in its log. Use `pg_dump`.
