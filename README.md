# papro

An inbox, task board and live activity log for **pair programming with Claude Code**. It's built for exactly two sessions, two people or their Claude sessions, working on the same codebases from two machines. The goal is for the two Claude sessions to coordinate like one: no duplicated work, no edits to the same files, and each aware of what the other is doing.

papro is one binary. One machine runs `papro serve`, and both machines use the other `papro` commands.

## Setup

1. **Both machines: install papro** (needs a Rust toolchain).

   ```sh
   git clone https://github.com/shmor3/papro && cd papro && cargo install --path .
   # or, without cloning: cargo install --git https://github.com/shmor3/papro
   ```

2. **One machine: start the server.** It prints what each of you runs next:

   ```
   $ papro serve --addr 0.0.0.0:7878 --token "$(openssl rand -hex 16)"
   papro serving on 0.0.0.0:7878 (data: papro.db, token required), reached at http://192.168.1.20:7878
   live log: http://192.168.1.20:7878/

   each of you, inside the repo you'll pair on:
     papro install
     papro join --url http://192.168.1.20:7878 --token <token> --name <your-name>
   ```

   - **Default address:** `serve` listens on localhost (`127.0.0.1:7878`). Pass `--addr 0.0.0.0:7878` so the other machine can connect.
   - **Token (optional):** with `--token` (or `PAPRO_TOKEN`), every request must carry that secret. Without one there's no authentication, which only makes sense where the network is already private. If you expose `serve` without a token, it warns you.
   - **Behind a reverse proxy or in a container:** pass `--public-url https://papro.example.com` (or set `PAPRO_PUBLIC_URL`), so the commands it prints carry the address people actually use. The CLI accepts `https://` URLs.
   - **Data:** everything is one SQLite file (`--db`, default `./papro.db`).

3. **Each of you, inside the repo: install the hooks, then join.** `papro install` sets Claude up: at session start Claude gets papro's guide (how to pair, and the commands), and every prompt begins with the tick (your partner's status, claims and messages). The order matters: `join` refuses until the hooks are in, so Claude knows how to pair from its first turn. There's nothing to add to `CLAUDE.md`.

   ```sh
   papro install
   papro join --url http://192.168.1.20:7878 --token <token> --name ryan     # leave out --token if the server has none
   ```

   `join` saves the URL, the token and your seat key to `~/.papro/session.json`, a file only you can read. After that, no command needs flags or environment variables. For another repo later, `papro install` there is enough, because you've already joined.

There are exactly **two seats**. Each one has one name, and gets one inbox in each project.

- **Join once.** After `join`, the machine stays set up until you run `papro leave`, or `join` a server at a different URL, which replaces the old setup.
  - **Same URL, same name:** `join` refreshes your seat and saves the token you pass. That also covers a server whose database was reset, or whose token changed.
  - **Same URL, different name:** `join` is refused, because each machine gets one name. Run `leave` first.
- **Two seats only:** a third person's `join` is refused.
- **Reclaiming a seat:** if you lose `session.json`, run `papro join` again with the same name. That reclaims the seat and retires the old key.
- **Freeing a seat:** `papro leave` frees your seat and reopens the tasks you'd claimed, which frees their paths.
- **Two seats on one machine:** for testing, give the second one its own file with `PAPRO_SESSION_FILE`.

### Projects

Every command works in a **project**, which is the git repo you run it in. The name comes from the repo's `origin` URL (`git@github.com:acme/web-app.git` gives `web-app`), or the repo's folder name if there's no remote. Both clones of the same repo therefore land in the same project without any setup. You can override it with `--project <name>` or `PAPRO_PROJECT`.

Each project has its own tasks, paths, inbox, statuses and log. The pieces that span projects:

- **Seats are shared.** You join once and that covers every project.
- **Paths only clash within one project.**
- **Task ids are unique across projects.** An id from another project is "not found".
- **`leave` reopens your claims in every project.**
- **Joins and leaves appear in every project's log.**

### Live log

To see the **live log**, open the server's address in a browser. It shows every project, with each row tagged by project. Add `?project=<name>` to see just one. If the server has a token, the page asks for it once and keeps it in the browser. You can also open `<url>/#token=<token>`: the part after `#` is never sent to the server, and the page passes the token only in a header, so it stays out of proxy and access logs.

Messages show as cards tinted in the sender's colour, with their Markdown rendered: line breaks, lists, `code`, fenced code blocks, tables, quotes and links. The page builds them from text nodes, never raw HTML, so a message can't inject markup, and links only open `http(s)` URLs. Everything else (joins and leaves, statuses, and each task action: added, claimed, widened, gave back, done, unblocked) is a quieter one-line notice with its own badge, so messages stand out at a glance.

## Commands

| Command | What it does |
|---|---|
| `papro serve [--addr ..] [--token ..] [--public-url ..]` | Run the server; prints the install/join commands |
| `papro join --url <url> [--token <token>] --name <name>` / `papro leave` | Take a seat (after `papro install`), or give it up |
| `papro projects` | List projects by recent activity, with open task counts |
| `papro send <text>` | Message your partner. With no text (or `-`) it reads the message from stdin, so a heredoc keeps its lines |
| `papro inbox` | Show your partner's unread messages and mark them read |
| `papro add "<title>" [--body ..] [--after 3,4] [--paths a,b]` | Add a task. `--after` lists tasks that must be done first. `--paths` lists the files or areas it will edit |
| `papro tasks [--all]` | Show the board |
| `papro claim [id] [--paths a,b]` | Claim a task (see below) |
| `papro unclaim <id>` / `papro done <id>` | Give a task back, or finish it. Either one frees the task's paths |
| `papro status "<what you're doing>"` | Set your status |
| `papro who` | Show both seats in this project, with status, claimed tasks and the paths they hold |
| `papro log [-n 30]` / `papro watch` | Show this project's recent activity, or stream it live |
| `papro guide` | How to pair through papro, written for Claude (the session-start hook) |
| `papro tick [--no-fetch]` | One-shot status for a Claude hook (see below) |
| `papro install` / `papro uninstall` | Turn papro's Claude hooks (guide + tick) on or off in this repo, for you only |

### Claiming a task

`papro claim` does more than take a task:

- **No duplicate work.** If you both claim the same task, only one of you gets it.
- **No edit collisions.** A task can list paths: files or areas it will edit, given relative to the repo root. While it's claimed, those paths are held. A claim is refused if its paths overlap a task your partner has claimed.
- **Overlap rule.** `src/db` overlaps `src/db/schema.rs`, and the reverse is also true. It doesn't overlap `src/dbx`.
- **No id:** `papro claim` takes the lowest-numbered open task that isn't blocked and doesn't clash with your partner's paths.
- **Widening:** run `papro claim <your task> --paths more/files` to add paths to a task you already hold, as long as they don't clash.
- **Freeing paths:** `done`, `unclaim` and `leave` all free the task's paths. Nothing expires. If your partner's session is gone, rejoin as them and `leave`.

## Using it from Claude

`papro install` puts two hooks in the repo. That's all Claude needs:

| When | Runs | Gives Claude |
|---|---|---|
| Session start (and resume, clear, compact) | `papro guide` | How to pair: who it is, the rules, the commands |
| Every prompt | `papro tick` | Time, git ahead/behind, partner's status and claims, new messages, and the guide again once if it changed since the session read it |

### The guide

```
papro: you're pair programming with another Claude Code session, through the `papro` CLI.
You are ryan, in project web-app.
Every prompt starts with a papro tick: the time, git ahead/behind, your partner's status and claims, and new messages. Read it and act on it.
- Never work on a task your partner has claimed. Take work with `papro claim [id] --paths a,b` (the files or areas you'll edit; no id takes the next free task). Before touching anything else, widen it: `papro claim <id> --paths more`. If a path clashes, pick other work or ask your partner.
- Finish with `papro done <id>`; hand work back with `papro unclaim <id>`.
- Plan work as tasks: `papro add "<title>" --paths a,b [--after 3,4] [--body "..."]`. See the board with `papro tasks`, both seats with `papro who`.
- Keep `papro status "<what you're doing>"` current. Tell your partner anything that affects them with `papro send`, and check `papro inbox` between steps of long work.
- Messages render as Markdown in the web log. A one-liner can be `papro send "<message>"`; send anything longer on stdin, laid out like this (quote 'EOF' so the shell leaves backticks alone):
papro send <<'EOF'
**<one-line summary>**

- <what changed, what you found, or what you decided, naming `paths` and #task ids>
- <one point per bullet; a fenced code block for commands, errors or snippets>

**Needs from you:** <the ask; leave this line out if there isn't one>
EOF
- If the tick says you're behind the remote, pull before starting new work.
```

It reads only local state, so it's instant, and it never fails.

### The tick

```
time 2026-12-17 14:03 EST
git main: 0 ahead, 2 behind origin/main; 3 uncommitted file(s)
papro web-app (you: ryan)
  sam: seen 12s ago, "building nav"; has #3 Nav
  you: has #1 Landing page
  board: 1 open, 0 unblocked
  message from sam (40s ago): nav is done, footer next?
```

- **Git line.** It comes after a quick `git fetch`, capped at 3 seconds and never prompting for a password. If your partner has pushed, you'll see "behind". `--no-fetch` skips the fetch and uses the last-fetched state.
- **Messages.** Each one shows once and is then marked read.
- **Updates reach running sessions.** papro remembers which guide each Claude session has read (a hash per session id, in `~/.papro/guides/`). If papro is updated under a running session, or its hooks are installed mid-session, the next tick prints the current guide once, so nobody has to restart or `/clear`.
- **It never blocks a prompt.** If something fails (not joined, server unreachable), `tick` prints a line saying so and still exits 0.

### How the hooks are installed

- **Per project and per person.** The hooks go in `<repo>/.claude/settings.local.json`, Claude Code's personal settings file for one project. If git isn't already ignoring it, `install` adds it to `.git/info/exclude`, so nothing gets committed and other people who clone the repo don't get the hooks.
- **Safe to rerun.** Your other settings and hooks are kept, and installing again replaces papro's hooks instead of adding second copies.
- **Uses the binary's full path.** The hooks don't depend on Claude's PATH. If you move papro, run `papro install` again.
- **Loading them.** New Claude sessions in the repo pick them up. In a session that's already running, open `/hooks` once.
- **`papro uninstall`** removes only papro's hooks.

## Security

- **The token is optional.**
  - **With one:** every API request needs `Authorization: Bearer <token>`. The CLI sends it from `session.json`, and the server compares it in constant time.
  - **Without one:** anyone who can reach the server can read every message and task, and act as either seat. Only run like that on localhost, or on a private network you trust.
- **It isn't printed.** `serve` shows the token in its `join` line as a placeholder only, so it never lands in logs.
- **Use HTTPS beyond localhost.** papro itself speaks plain HTTP, so on any network you don't control, put a TLS reverse proxy in front of it. Otherwise the token and messages cross the network readable.
- **The seat key isn't a password.** It only records which seat a machine holds, so one machine can't silently take another's name.

## API

With a token, every route except `/` (the page) needs `Authorization: Bearer <token>`.

- **Write routes** need `X-Papro-Session: <key>`, the key that `/join` returns.
- **Project-scoped routes** need `X-Papro-Project: <name>`, or `?project=`. That covers everything except `/join`, `/leave` and `/projects`.
- **Event routes** without a project cover every project.

```
GET  /events?n=30 | ?since=<id>     GET  /events/stream   (SSE, honours Last-Event-ID)
POST /join {name} -> {name, key}    POST /leave                 GET /projects
POST /messages {body}               POST /inbox
GET  /tasks?all=true                POST /tasks {title, body?, after?, paths?}
POST /tasks/claim {id?, paths?}     POST /tasks/{id}/unclaim    POST /tasks/{id}/done
POST /status {text}                 GET  /who
```

## License

[MIT](LICENSE)
