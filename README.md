# PAPRO

An inbox, task board and live activity log for **pair programming**: exactly two sessions (two people, or their Claude sessions) on one codebase over a local network.

It's one binary. One laptop runs `papro serve`, and both laptops use the other `papro` commands.

## Setup

On the **host** laptop:

```sh
cargo install --path .
export PAPRO_TOKEN=$(openssl rand -hex 16)   # give this to your pair
papro serve                                   # listens on 0.0.0.0:7878, data in ./papro.db
ipconfig getifaddr en0                        # your LAN IP, for your pair
```

On **both** laptops, put these in your shell profile:

```sh
export PAPRO_URL=http://<host-ip>:7878   # the host can skip this (defaults to 127.0.0.1)
export PAPRO_TOKEN=<shared token>
```

Then each session takes a seat once, under a name it picks:

```sh
papro join ryan        # letters, digits, - or _
```

There are exactly **two seats**, and each one has one name and one inbox.

- **Joining:** `join` saves a seat key to `~/.papro/session.json`, and later commands send it automatically. A third `join` is refused. A session that has joined can't rename itself.
- **Reclaiming a seat:** if you lose the key or restart, run `papro join` with the same name. That reclaims the seat and retires the old key.
- **Freeing a seat:** `papro leave` frees your seat and reopens the tasks you'd claimed, which frees their paths.
- **Two seats on one laptop:** for testing, give the second session its own file with `PAPRO_SESSION_FILE`.

To see the **live log**, open `http://<host-ip>:7878/?token=<token>` in a browser.

## Commands

| Command | What it does |
|---|---|
| `papro join <name>` / `papro leave` | Take a seat, or give it up |
| `papro send <text>` | Message your partner |
| `papro inbox` | Show your partner's unread messages and mark them read |
| `papro add "<title>" [--body ..] [--after 3,4] [--paths a,b]` | Add a task. `--after` lists tasks that must be done first. `--paths` lists the files or areas it will edit |
| `papro tasks [--all]` | Show the board |
| `papro claim [id] [--paths a,b]` | Claim a task (see below) |
| `papro unclaim <id>` / `papro done <id>` | Give a task back, or finish it. Either one frees the task's paths |
| `papro status "<what you're doing>"` | Set your status |
| `papro who` | Show both seats, with status, claimed tasks and the paths they hold |
| `papro log [-n 30]` / `papro watch` | Show recent activity, or stream it live |

### Claiming a task

`papro claim` does more than take a task:

- **No duplicate work.** If you both claim the same task, only one of you gets it.
- **No edit collisions.** A task can list paths: files or areas it will edit, given relative to the repo root. While it's claimed, those paths are held. A claim is refused if its paths overlap a task your partner has claimed.
- **Overlap rule.** `src/db` overlaps `src/db/schema.rs`, and the reverse is also true. It doesn't overlap `src/dbx`.
- **No id:** `papro claim` takes the lowest-numbered open task that isn't blocked and doesn't clash with your partner's paths.
- **Widening:** run `papro claim <your task> --paths more/files` to add paths to a task you already hold, as long as they don't clash.
- **Freeing paths:** `done`, `unclaim` and `leave` all free the task's paths. Nothing expires. If your partner's session is gone, rejoin as them and `leave`.

## Using it from Claude

Add something like this to the project's `CLAUDE.md`:

```md
We pair with another engineer's Claude session through the `papro` CLI.
- Once per session: `papro join <name>` (if it says you already joined, carry on).
- At the start and between steps: `papro inbox`, `papro who`, `papro tasks`.
- Take work with `papro claim` and never work on a task your partner has claimed. Finish it with `papro done <id>`.
- Claim with the paths you'll edit (`papro claim <id> --paths a,b`), and widen the claim before touching anything else. If a path clashes, pick other work or `papro send` your partner.
- Keep `papro status "<what you're doing>"` current, and tell your pair about decisions that affect them with `papro send`.
```

## Security

- **Traffic is plain HTTP.** Anyone on the same network can read the token and the messages. Use papro only on networks you trust.
- **The token can be saved in your browser.** Web log URLs that include `?token=` stay in your browser history.

## API

All routes except `/` need `Authorization: Bearer <token>`, or `?token=` for the event stream. Write routes also need `X-Papro-Session: <key>`, the key that `/join` returns.

```
GET  /events?n=30 | ?since=<id>     GET  /events/stream   (SSE, honours Last-Event-ID)
POST /join {name} -> {name, key}    POST /leave
POST /messages {body}               POST /inbox
GET  /tasks?all=true                POST /tasks {title, body?, after?, paths?}
POST /tasks/claim {id?, paths?}           POST /tasks/{id}/unclaim    POST /tasks/{id}/done
POST /status {text}                 GET  /who
```
