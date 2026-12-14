# KeepProven

Self-hosted database backup and restore with a web dashboard.
Rust (server and agent), PostgreSQL and SvelteKit.

Still young: try a restore before you rely on it.

**Installation guide** with commands and screenshots for Community, Commercial Starter and
Enterprise: <https://docs.keepproven.com> ([Bahasa Indonesia](https://docs.keepproven.com/id)).

## Features

Done:

- [x] Login with roles (admin, operator, viewer)
- [x] Audit log
- [x] Agents with one-time enrollment
- [x] PostgreSQL, MySQL, MariaDB, MongoDB and SQLite backup and restore to S3 or MinIO
- [x] Compressed and encrypted backup files
- [x] Live job logs
- [x] Encrypted API payloads, can be turned off
- [x] Encryption for sensitive data in the database
- [x] Optional Cloudflare Turnstile on login
- [x] HTTPS behind a reverse proxy
- [x] Community, Commercial Starter and Enterprise editions with offline license keys
- [x] Indonesian and English UI, dark mode
- [x] Schedules, and retention by days, months or GFS
- [x] Live dashboard
- [x] Telegram, Mattermost, Slack, JSON webhook and e-mail alerts
- [x] Download backup files
- [x] Edit databases, storage, backups, alerts, users and agent names
- [x] SSH tunnels to databases
- [x] SFTP, FTP/FTPS and Samba storage
- [x] Redis, Elasticsearch and OpenSearch
- [x] Incremental backups for MySQL, MariaDB, MongoDB and PostgreSQL
- [x] Key rotation and agent revocation
- [x] Immutable backups with S3 Object Lock
- [x] Copies of every backup in up to two more storages
- [x] Kubernetes manifest for the agent
- [x] PostgreSQL point-in-time recovery
- [x] REST API tokens and the `dbm` command line
- [x] Client workspaces and reports with your own name and logo
- [x] Profiles with photo and preferences, and a list of signed-in devices

Planned:

- [ ] Google Drive storage

## Editions

Community is free. Commercial Starter and Enterprise are unlocked by a license key that your
server checks offline. Agents, databases and destinations are unlimited in every edition.

- Community: PostgreSQL, MySQL, MariaDB and SQLite to S3 or SFTP, 3 users.
- Commercial Starter: adds MongoDB, Redis, FTP, SMB, incremental backups for MySQL, MariaDB
  and MongoDB, SSH tunnels, download links and e-mail alerts, 25 users. Bought per year from
  a KeepProven cloud account.
- Enterprise: adds Elasticsearch, OpenSearch, incremental PostgreSQL, GFS retention, audit
  log export, copies to several storages, point-in-time recovery, API tokens and the CLI, report branding, several tenants and unlimited users.

Paste the key in Settings, or run `dbm-server license install <file>` on the server. When a
key ends there are 14 days of grace, then the installation goes back to Community; nothing
is deleted.

## Run

```bash
cp .env.example .env
```

Set `POSTGRES_PASSWORD` and `DBM_MASTER_KEY` (`openssl rand -base64 32`), then:

```bash
docker compose up -d --build
```

Open http://localhost:8080 and create the admin account right away.

Keep a copy of `DBM_MASTER_KEY`. Encrypted data cannot be recovered without it.

## Deploy with images

Server and agent images for amd64 and arm64 are published to GitHub Container Registry,
so the host only needs Docker, not the source:

```bash
mkdir dbm && cd dbm
```

```bash
curl -fsSLO https://raw.githubusercontent.com/databasemanager-tech/database-manager/main/deploy/docker-compose.yml
```

```bash
curl -fsSL -o .env https://raw.githubusercontent.com/databasemanager-tech/database-manager/main/.env.example
```

In `.env`, set `POSTGRES_PASSWORD` (`openssl rand -hex 24`), `DBM_MASTER_KEY`
(`openssl rand -base64 32`) and preferably `DBM_VERSION`, then:

```bash
docker compose up -d
```

Open http://localhost:8080. For the agent, create a token on the Agents page, then:

```bash
DBM_ENROLL_TOKEN=<token> docker compose --profile agent up -d
```

For HTTPS, also put [Caddyfile](deploy/Caddyfile) next to the compose file, set `DBM_DOMAIN`
and `DBM_TRUST_PROXY=true`, and use `--profile https`.

To update, change `DBM_VERSION`, take a database dump, then
`docker compose --profile https --profile agent pull` and `up -d` with the same profiles.

A new release is published by pushing a version tag:

```bash
git tag v0.1.0 && git push origin v0.1.0
```

## Agent

On a Linux server with Docker, create a token on the Agents page and paste the `curl` command
it shows. The agent runs as a container on the host's network, so it reaches databases the way
that host does. The command asks for the agent image that matches the server's version, and uses `latest` when that version is not published. A database on another machine that only listens on `127.0.0.1` needs an SSH
tunnel. Open KeepProven on its public https address first, or the command points at an address
the server cannot reach.

With Docker Compose instead:

```bash
DBM_ENROLL_TOKEN=<token> docker compose --profile agent up -d --build agent
```

On Kubernetes, use [`deploy/k8s/agent.yaml`](deploy/k8s/agent.yaml); the steps are at the top
of the file. Run one replica per agent.

The agent connects to your database and storage, so use addresses it can reach
(`host.docker.internal` for something running on the Docker host). On Linux that service has
to listen on more than `127.0.0.1`.

A transfer that makes no progress for a minute fails instead of waiting; shorter drops and
slow links (tested down to 800 kbit/s) are ridden out. If the link drops for good,
the unfinished file stays as `<name>.part`; the next backup to that folder removes ones a day
old. On S3 it stays as an incomplete multipart upload, so add a lifecycle rule that aborts
those after a day or two.

### Immutable backups

On an S3 destination, choose Governance or Compliance and a number of days. Each new backup is
locked for that long, so it cannot be deleted or changed, by anyone in Compliance mode. The
bucket must have been created with Object Lock; the agent checks it and fails the backup (and
removes the file) if the lock cannot be set. Compliance cannot be undone, even by the S3 account
owner, and the storage is billed until the lock ends. Locked backups cannot be deleted in
the app and are skipped by retention until then. Needs agent 0.4.13 or later.

A restore downloads the whole backup file and checks it before touching the database, so
the agent needs that much free space in its temporary folder (`/tmp` in the container, or
wherever `TMPDIR` points). Give the agent at least 256 MB of memory; a 4 GB MongoDB
restore peaks at about 170 MB.

## SSH tunnels

Add the tunnel on the SSH Tunnel page, then choose it on a database. The database host and
port are as seen from the SSH server. The first host key seen is remembered; a changed key
stops the connection. Download links are only available for S3 destinations.
The tunnel is saved with the database password: changing it, or editing the tunnel's host
or user, asks for the password again.
Through a tunnel, PostgreSQL, Elasticsearch and OpenSearch still check the certificate
against the database host with `verify-full`. The MySQL, MariaDB, MongoDB and Redis tools
cannot, so the form does not offer `verify-full` there once a tunnel is chosen; use `require`.

## SQLite

The agent only touches files inside its `DBM_SQLITE_ROOT` (`/sqlite` in Docker). Set
`DBM_SQLITE_DIR` to a host folder writable by uid 10001, or use the Docker volume. Add the
database with the folder below that root, then use the file name as the database name.
A backup waits up to a minute for a program that is writing. A restore over an existing
file is written into it under SQLite's locks, so its owner, permissions and WAL mode stay
and an application that has it open goes on with the restored data. The agent needs write
access to that file and its `-wal` and `-shm` files (for example a shared group and mode
664); otherwise restore under a new name.

## Redis, Elasticsearch, OpenSearch

A Redis backup is the whole instance. Restoring replaces keys of the same name and leaves
the others; functions are not included, and the target should not be older than the source.
The backup user needs `+sync` and `+info`. Restoring needs `+restore`, `+select` and `+info`
on all keys (`~*`); a target older than the agent's Redis, or Valkey, gets the keys written
one by one and needs `+@write` instead of `+restore`. A key is only replaced once it has
been written in full, so a refused restore leaves it as it was.

A MySQL or MariaDB user that cannot see stored procedures and functions gets a dump without
them and no error, so the job log warns. Grant `SHOW_ROUTINE` on MySQL, `SHOW CREATE ROUTINE`
on MariaDB 11.3+, or `SELECT` on `mysql.proc` on older MariaDB.

For Elasticsearch and OpenSearch use one index name, or `_all`. Restoring deletes and
recreates the index. Data streams, templates and users are not included.
The backup user needs `read`, `view_index_metadata`, `monitor` and `maintenance` on the
indices (OpenSearch: `read`, `indices:admin/get`, `indices_monitor`, `indices:admin/refresh*`,
and on 3.x the cluster permission `indices:data/read/scroll*`). Restoring needs `manage` and
`write` (OpenSearch: also `indices:admin/delete`, `indices:admin/aliases*`, and on 3.x
`indices:data/write/bulk*`). A missing right is named in the job log. Elasticsearch
rights are checked first, so the index is left alone when one is missing. On OpenSearch the
agent first tries creating the index and a bulk write in ways that change nothing, and stops
there if either is refused.

## Incremental backups

For MySQL and MariaDB add a full backup, then an incremental one that follows it. The server
needs the binary log on in ROW format, and the user `REPLICATION SLAVE` and
`REPLICATION CLIENT` (MariaDB: `BINLOG MONITOR`), on MySQL also `FLUSH_TABLES` (or `RELOAD`).
MySQL has to be 8.4 or newer. If the log
was purged, a new full backup is taken. A restore goes into a new or empty database.
Replaying also needs `BINLOG_ADMIN` (MariaDB: `BINLOG REPLAY`) for the restoring user.
A big transaction is replayed as one statement, so the target server may need a larger
`max_allowed_packet` (up to 1G) than the default 64M, and the agent host about twice the
size of the largest transaction in free memory while restoring.

Restoring MySQL or MariaDB triggers and functions with a user who is not an administrator
needs `log_bin_trust_function_creators=ON` when the binary log is on, and for objects
created by someone else `SET_ANY_DEFINER` (MySQL 8.0: `SET_USER_ID`, MariaDB: `SET USER`),
plus `SYSTEM_USER` if that creator has it.

For MongoDB the full backup takes the whole instance (database name `_all`) from a replica
set, and the incremental ones keep its oplog. The backup user needs the `backup` role; replaying
increments needs the `restore` role plus a role that allows `anyAction` on `anyResource`
(`root` has both). Restoring writes every database back but
leaves the target's accounts alone; restore an incremental snapshot to get a single moment.

For PostgreSQL 17, 18 or 19 the full backup `_all` is a physical copy of the whole cluster.
The server needs `summarize_wal=on`, and the user the `REPLICATION` attribute with a
replication line in `pg_hba.conf`. Restoring writes a data directory into the agent's restore
folder (`DBM_PGDATA_DIR`, or the Docker volume); give it to the `postgres` user and start a
server of the same major version on it. Only one tablespace is supported.

MySQL, MariaDB and MongoDB incremental backups restore to a point in time. PostgreSQL does too
when the increment is taken from the write-ahead log: set `max_slot_wal_keep_size` on the
database server, run it every few minutes, and PostgreSQL replays the log when the restored
folder is first started.

The MySQL and MariaDB incremental files hold the binary log of the whole server. Schema changes made across
databases while using the backed up one are replayed too.

When an incremental backup is replaced by a full one three times in a row, an alert is sent
once and the Backups page shows a warning on that entry.

## Workspaces

One account can work in several teams. Create a client workspace under Profile, or invite an
existing account from Users; nobody joins without accepting. Each workspace keeps its own
agents, data, users and plan.

## API and CLI

Create a token under Profile. It acts as you, with your role, and can list and run
backups, restore, and follow jobs; changing backup entries is a separate choice. The `dbm` command ships in the agent image:

```bash
docker run --rm --network host --entrypoint dbm \
  -e DBM_SERVER_URL -e DBM_SERVER_FINGERPRINT -e DBM_API_TOKEN \
  ghcr.io/databasemanager-tech/database-manager-agent:latest run nightly --wait
```

### AI assistants (MCP)

`dbm mcp` lets an AI assistant create, run and restore backups with the same
token. Creating a token in the app shows the configuration to paste. Tick "May create and edit
backup entries" if it should set schedules. It never gets database or storage passwords and
cannot delete anything.

`dbm` alone lists the commands; add `--json` for scripts. Without payload encryption the same
routes can be called directly with `Authorization: Bearer <token>` and, on changes, the header
`x-dbm-csrf: 1`.

## Backups

Add a database and a destination (S3, SFTP, FTP or Samba), then create a backup with a schedule or run it by hand.
A new retention setting applies to backups made after it. Passwords are
encrypted in the browser for the agent, which needs `https` or `localhost`.

Backup files are encrypted with [age](https://age-encryption.org). Download the keys from
Settings and keep them somewhere else: without them the files cannot be opened if the
server is lost. A file is plain age over zstd, so a backup restores without the server:

```bash
age -d -i dbm-backup-keys.txt backup.dump.zst.age | zstd -dc | pg_restore -d newdb --no-owner
age -d -i dbm-backup-keys.txt backup.sql.zst.age | zstd -dc | mysql newdb      # MySQL, MariaDB
age -d -i dbm-backup-keys.txt backup.archive.zst.age | zstd -dc | mongorestore --archive --nsFrom 'shop.*' --nsTo 'newdb.*'
age -d -i dbm-backup-keys.txt backup.sql.zst.age | zstd -dc | sqlite3 new.db   # SQLite
age -d -i dbm-backup-keys.txt backup.rdb.zst.age | zstd -dc > dump.rdb         # Redis
```

For Redis, put `dump.rdb` in the data folder of a stopped server of the same or newer
version, with `appendonly no`, then start it.

On S3, the Download button gives a link that works for five minutes; a download that has
started keeps going after that.

## HTTPS

Caddy sits in front of the server. Without `DBM_DOMAIN` it serves https://localhost with its
own local certificate authority. With a public domain it gets a Let's Encrypt certificate;
ports 80 and 443 must be reachable and `DBM_HTTPS_BIND=0.0.0.0`.

Set `DBM_TRUST_PROXY=true`, then:

```bash
docker compose --profile https up -d
```

## Settings

All settings are in `.env`, see [.env.example](.env.example).

| Variable | Description |
|---|---|
| `DBM_E2EE` | `on` or `off`. Payload encryption on top of HTTPS |
| `DBM_VERSION` | Image version when deploying with images |
| `DBM_TURNSTILE_SITE_KEY`, `DBM_TURNSTILE_SECRET_KEY` | Turnstile keys, leave empty to disable |
| `DBM_TURNSTILE_HOSTNAMES` | Allowed hostnames, for example `localhost` |
| `DBM_PROXY_HOST` | With `DBM_TRUST_PROXY=true`, the proxy whose `X-Forwarded-For` is believed (host name or IP, default the bundled proxy) |
| `DBM_COOKIE_SECURE` | `false` only for plain HTTP on a trusted machine |
| `DBM_SMTP_URL`, `DBM_SMTP_FROM` | Mail server and sender for e-mail alerts, both or neither (`smtps://user:password@host:465`) |
| `DBM_PUBLIC_URL` | Address of this installation, for example `https://dbm.example.com`, used in links in e-mail |
| `DBM_BACKUP_EXTRA_RECIPIENT` | An age public key (`age1...`) every backup is also encrypted to; keep its private key offline |
| `DBM_PRIVATE_WEBHOOKS` | `false` on a shared installation: alert webhooks may only use public addresses |
| `DBM_SQLITE_DIR` | Host folder with SQLite files for the agent |
| `DBM_PGDATA_DIR` | Host folder for PostgreSQL cluster restores |
| `DBM_ALLOW_UNSIGNED_RESTORE` | Agent: `true` to restore backups made before signing existed |

## Production

- Serve it over HTTPS (above) and set `DBM_TRUST_PROXY=true` behind a proxy.
- Back up the application database, for example
  `docker compose exec -T db pg_dump -U dbm -Fc dbm > dbm.dump`, and keep `DBM_MASTER_KEY`
  and the backup keys somewhere else.
- Update (when built from source) with `git pull`, then `docker compose --profile https --profile agent up -d --build`.
  Migrations run on start. Take a dump first.
- Slow? `docker compose exec -T db psql -U dbm -d dbm < deploy/db-audit.sql` lists the costly
  queries, large tables, unused indexes and vacuum state.

## Keys and agents

To replace the master key, stop the server, then:

```bash
export DBM_NEW_MASTER_KEY=$(openssl rand -base64 32)
```

```bash
docker compose run --rm -e DBM_NEW_MASTER_KEY server dbm-server rotate-master-key
```

Put the new key in `.env` and start the server again. `dbm-server rotate-transport-key`
replaces the payload encryption key the same way; restart each agent once with the
`DBM_SERVER_FINGERPRINT` it prints.

If an agent's files may have leaked, revoke it on the Agents page, link the real one again
with the token shown (`DBM_RELINK_TOKEN`), and change its database and storage passwords.

## Reset password

From the server console:

```bash
docker compose exec server dbm-server reset-password you@example.com
```

## Tenants

One installation can serve several customers, each with its own accounts, agents, backups and
encryption keys. The first administrator you create belongs to the `default` tenant. Add others
from the server console:

```bash
docker compose exec server dbm-server tenant create acme "Acme Inc" boss@acme.example
docker compose exec server dbm-server tenant list
```

A second tenant needs the Enterprise edition. The database enforces the separation: requests
run as a role under row-level security, so a query that forgets to filter by tenant still
sees only its own rows.

## Development

```bash
docker compose up -d db
set -a; . ./.env; set +a; cargo run -p dbm-server
```

```bash
pnpm --dir web install
pnpm --dir web dev
```

Tests:

```bash
cargo test
pnpm --dir web check && pnpm --dir web test
```

## License

[FSL-1.1-ALv2](LICENSE.md): free to use, change and run yourself, not to offer as a competing
service; each release becomes Apache 2.0 two years after it is published. The commercial
editions are described in [COMMERCIAL.md](COMMERCIAL.md).
