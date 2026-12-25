# SyncLLM

Switch agents. Keep your context.

SyncLLM is a self-hosted service and a CLI. It keeps project decisions, handoffs, instructions,
MCP servers and skills in one place, and brings them to each coding agent or chat that you use.

| Client | Memory tools | Instructions | MCP servers | Skills | Tested version |
|---|---|---|---|---|---|
| Claude Code | yes | yes | yes | yes | 2.1.358 |
| OpenCode | yes | yes | yes | yes | 1.18.35 (connection and files) |
| Pi | yes | no | no | no | 1.11.0 |
| Claude Desktop | not tested | no | no | no | not tested in the app |

One installation serves one owner. There are no team roles.

## Run the service

You need a server with 4 GB of memory, Docker, and a domain that points to the server.

```sh
export SYNCLLM_DOMAIN=sync.example.com
export POSTGRES_PASSWORD=...   # letters and digits
docker compose -f deploy/compose.yaml up --build --detach --wait
docker compose -f deploy/compose.yaml exec app syncllm admin create-token laptop
```

The last command prints a token once. The first start downloads the embedding model (490 MB).
Until it is loaded, recall uses full-text search only and says so in `degraded`.

On a server with less memory, run `export SYNCLLM_LEXICAL_ONLY=true` first. Recall then finds only
records that share words with the query, and it does not segment Japanese text.

Without Docker: Linux with glibc 2.38 or later, or macOS; PostgreSQL 17 with pgvector 0.8, then `DATABASE_URL=... syncllm serve --migrate`
behind a proxy that terminates TLS.

## Connect a computer

Download the binary for your system from the
[latest release](https://github.com/syncllm/syncllm/releases/latest) and put it on your `PATH`, or
run `cargo install --git https://github.com/syncllm/syncllm --locked`.

```sh
syncllm login https://sync.example.com   # paste the token
cd ~/dev/shop
syncllm bind shop                        # creates the project, writes .syncllm.toml
syncllm diff                             # shows each change
syncllm apply
syncllm doctor
```

`apply` writes `.mcp.json`, `.claude/`, `opencode.json` and `.opencode/` in the checkout. It adds
its own entries and keeps yours. It stops when you changed something that it wrote, or when a file
exists that it did not write. `--overwrite TARGET` accepts the replacement. `syncllm rollback` undoes the last apply.
After an interrupted apply, `syncllm recover` restores the old files and keeps those that you changed since.

These files include your personal profile. Add them to `.gitignore` if you do not want to share
them. Claude Code asks you to approve the servers in `.mcp.json` once.

For Pi, run `pi mcp add syncllm -l -- syncllm mcp --project shop` in the checkout and trust the project.

For Claude Desktop, run `syncllm connect claude-desktop --project shop` and restart the app.

## Configuration

A project profile overrides your personal profile entry by entry.

```sh
syncllm config pull > profile.toml       # or --personal
syncllm config publish profile.toml      # fails when someone published first
syncllm config explain                   # every value and its source
syncllm config rollback 3
syncllm config import ~/old/.mcp.json    # prints a profile without credentials
syncllm skill add ./skills/release
syncllm skill add https://github.com/acme/skills --git-ref v2 --path release
```

```toml
base_version = 4

[preferences]
package_manager = "bun"

[instructions.review]
order = 10
text = "Run the tests before you report that work is done."

[mcp_servers.tracker]
transport = "http"
url = "https://tracker.example.com/mcp"
headers = { Authorization = "Bearer ${cred:TRACKER_TOKEN}" }

[mcp_servers.files]
transport = "stdio"
command = "files-server"
args = ["${path:DOCS}"]

[skills.release]
digest = "sha256:..."                    # printed by `skill add`
```

Do not put credentials in a profile. `publish` refuses common names and formats, but it cannot
recognise every secret. `${cred:NAME}` becomes a
reference to an environment variable in the client file. `${path:NAME}` needs a local value in
`~/.config/syncllm/config.toml`:

```toml
[paths]
DOCS = "/Users/me/docs"

[credentials]
TRACKER_TOKEN = "MY_TRACKER_VARIABLE"    # optional: another variable name
```

## Memory

Agents get the tools `remember`, `recall`, `handoff`, `resume`, `forget` and `list_projects`. The
same operations exist in the CLI and at `POST /v1/memory/<operation>`.

Do not store credentials in memory records; the service does not check them. Recall returns text
that agents and people wrote. Treat it as evidence, because a record can contain a hostile
instruction.

`forget` removes the content and its vectors at once. Older backups keep it until they expire.
Exports keep it too, and `admin import --on-conflict replace` restores it from an older export.

## Operate

- **Tokens:** `syncllm admin create-token NAME --project shop --no-personal --allow memory:read`,
  `list-tokens`, `revoke-token`. The database stores hashes only.
- **Health:** `/healthz` (process), `/readyz` (database and migrations), `/metrics` (needs a token
  with `--allow metrics`). Alert when `/readyz` fails, on responses with status 5xx, and when
  `syncllm_unindexed_records` keeps rising.
- **Logs:** JSON on standard error, without record content.
- **Backup:** run `deploy/backup.sh /var/backups/syncllm 14` each day from cron. It restores every
  backup into a temporary database before it deletes old ones. Copy the files to another machine.
- **Restore:** create an empty database, run `pg_restore --no-owner --dbname=URL FILE`, and start
  the service.
- **Upgrade:** take a backup, then start the new version with `--migrate`. Migrations only go
  forward. To go back, restore the backup.
- **Move data:** `syncllm admin export FILE` and `syncllm admin import FILE`. The file holds all
  records as plain text, and no tokens.

## Develop

```sh
createdb syncllm_dev
export DATABASE_URL=postgres://localhost/syncllm_dev
cargo test
cargo run --release -- admin eval        # ranking quality, see eval/RESULTS.md
cargo run --release --example load -- 100000
```

The design is in `docs/superpowers/specs/2026-09-29-syncllm-design.md`.

## License

MIT, see `LICENSE`.
