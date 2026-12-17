# PAPRO

A shared inbox, task board, locks and live activity log for two people (and their Claude sessions) pairing on one codebase over a local network.

It's one binary. One laptop runs `papro serve`, and both laptops use the other `papro` commands.

## Setup

On the **host** laptop:

```sh
cargo install --path .
export PAPRO_TOKEN=$(openssl rand -hex 16)   # give this to your pair
papro serve                                   # listens on 0.0.0.0:7878, data in ./papro.db
ipconfig getifaddr en0                        # your LAN IP, for your pair
```

On **both** laptops (put these in your shell profile):

```sh
export PAPRO_URL=http://<host-ip>:7878   # the host can skip this (defaults to 127.0.0.1)
export PAPRO_TOKEN=<shared token>
export PAPRO_USER=ryan                    # your name: letters, digits, - or _
```

To see the **live log**, open `http://<host-ip>:7878/?token=<token>` in a browser.

## Commands

| Command | What it does |
|---|---|
| `papro send <who\|all> <text>` | Message one person, or everyone |
| `papro inbox` | Show unread messages and mark them read |
| `papro add "<title>" [--body ..] [--after 3,4]` | Add a task. `--after` lists tasks that must be done first |
| `papro tasks [--all]` | Show the board |
| `papro claim [id]` | Claim a task. With no id, claims the next unblocked task. Only one person can win a claim |
| `papro unclaim <id>` / `papro done <id>` | Give a task back, or finish it. Either one releases the task's locks |
| `papro lock <path> [--note ..] [--task id] [--ttl 30]` | Lock a path or an area |
| `papro unlock <path> [--force]` / `papro locks` | Release a lock, or list all locks |
| `papro status "<what you're doing>"` | Set your status |
| `papro who` | Show who's around, plus their status, tasks and locks |
| `papro log [-n 30]` / `papro watch` | Show recent activity, or stream it live |

### How locks work

- **Paths are relative to the repo root.** A lock can also name an area, like `auth`.
- **Overlap counts as a conflict.** If `src/db` is locked, nobody else can lock `src/db/schema.rs`, and the reverse is also true.
- **Locks expire if you go quiet.** A lock lapses after `--ttl` minutes with no activity from you. Any `papro` command you run renews all your locks, so they lapse only when you go quiet, for example when your laptop sleeps.
- **Task locks follow the task.** A lock made with `--task` is released when that task is done or given back.

## Using it from Claude

Add something like this to the project's `CLAUDE.md`:

```md
We pair with another engineer's Claude session through the `papro` CLI.
- At the start and between steps: `papro inbox`, `papro who`, `papro tasks`.
- Take work with `papro claim` and never work on a task claimed by someone else. Finish it with `papro done <id>`.
- Before editing a file or area, run `papro lock <path> --task <id>`. If it's locked, pick other work or `papro send` the owner.
- Keep `papro status "<what you're doing>"` current, and tell your pair about decisions that affect them with `papro send`.
```

## Security

- **Traffic is plain HTTP.** Anyone on the same network can read the token and the messages. Use papro only on networks you trust.
- **The token can be saved in your browser.** Web log URLs that include `?token=` stay in your browser history.

## API

All routes except `/` need `Authorization: Bearer <token>`, or `?token=` for the event stream. Write routes also need `X-Papro-User: <name>`.

```
GET  /events?n=30 | ?since=<id>     GET  /events/stream   (SSE, honours Last-Event-ID)
POST /messages {to, body}           POST /inbox
GET  /tasks?all=true                POST /tasks {title, body?, after?}
POST /tasks/claim {id?}             POST /tasks/{id}/unclaim    POST /tasks/{id}/done
GET  /locks                         POST /locks {path, note?, ttl_min?, task?}
POST /locks/release {path, force?}  POST /status {text}         GET /who
```
