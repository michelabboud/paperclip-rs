# Backups of the database

The server copies its SQLite database by itself, once an hour by default, into
`<PAPERCLIP_HOME>/instances/<instance>/data/backups`. A copy is taken at one
moment while others go on working, is read once from front to back, and is
compressed: `paperclip-YYYYMMDD-HHMMSS.sqlite.gz`, in UTC. Only the user of the
server can read it.

**It holds everything that the database has**, among it secrets in their
encrypted form. The key for those is not in it: `PAPERCLIP_SECRETS_MASTER_KEY`,
or the key file below the folder of the instance. Keep that somewhere else.
Uploaded files and the folders of agents are not in it either.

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
of each month. Only files with the name above are ever removed.

A copy is not made when less is free on the disk than twice the size of the
database and 256 MB.

To make one now, as an administrator of the instance:
`POST /api/instance/database-backups`.

## Going back to one

1. Stop the server.
2. Put the database away, with what belongs to it: `paperclip.db`,
   `paperclip.db-wal` and `paperclip.db-shm`. A new database must not find an
   old `-wal` beside it.
3. `gunzip -c paperclip-….sqlite.gz > paperclip.db`
4. `chmod 600 paperclip.db`, and start the server.

## PostgreSQL

This server does not copy it, and says so in its log. Use `pg_dump`.
