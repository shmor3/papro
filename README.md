# PAPRO

An inbox, task board and live activity log for **pair programming**: exactly two sessions (two people, or their Claude sessions) working over a local network, across as many projects as you share.

It's one binary. One laptop runs `papro serve`, and both laptops use the other `papro` commands.

## Setup

papro has **no authentication**. Anyone who can reach the server can read and write everything on it, so run it where the network itself is the boundary: on a private network you trust, or on localhost.

1. **Both laptops: install papro.**

   ```sh
   cargo install --git https://github.com/shmor3/papro      # or, from a clone: cargo install --path .
   ```

2. **The server.** Use a shared one (for example `https://papro.example.com`, behind an HTTPS proxy), or run your own: `papro serve` listens on localhost and prints what each of you runs next:

   ```
   $ papro serve
   papro serving on 127.0.0.1:7878 (data: papro.db), reached at http://127.0.0.1:7878
   live log: http://127.0.0.1:7878/

   each of you, inside the repo you'll pair on:
     papro install
     papro join --url http://127.0.0.1:7878 --name <your-name>
   ```

   - **Other machines:** `--addr 0.0.0.0:7878` lets other machines connect. `serve` then warns, because anyone on that network can use it.
   - **Behind a proxy or in a container:** pass `--public-url https://papro.example.com` (or set `PAPRO_PUBLIC_URL`), so the commands it prints carry the address people actually use.

3. **Each of you, inside the repo: install the hook, then join.** The order matters: `join` refuses until the repo has the tick hook, so Claude sees your partner from its first turn.

   ```sh
   papro install
   papro join --url https://papro.example.com --name ryan
   ```

   `join` saves the URL and your seat key to `~/.papro/session.json`, a file only you can read. After that, no command needs flags or environment variables. For another repo later, `papro install` there is enough, because you've already joined.

There are exactly **two seats**. Each one has one name, and gets one inbox in each project.

- **Join once.** After `join`, the laptop stays set up until you run `papro leave`, or `join` a papro at a different URL, which replaces the old setup.
  - **Same URL, same name:** `join` refreshes your seat. That also covers a server whose database was reset.
  - **Same URL, different name:** `join` is refused, because each laptop gets one name. Run `leave` first.
- **Two seats only:** a third person's `join` is refused.
- **Reclaiming a seat:** if you lose `session.json`, run `papro join` again with the same name. That reclaims the seat and retires the old key.
- **Freeing a seat:** `papro leave` frees your seat and reopens the tasks you'd claimed, which frees their paths.
- **Two seats on one laptop:** for testing, give the second one its own file with `PAPRO_SESSION_FILE`.

### Projects

Every command works in a **project**, which is the git repo you run it in. The name comes from the repo's `origin` URL (`git@github.com:acme/web-app.git` gives `web-app`), or the repo's folder name if there's no remote. Both clones of the same repo therefore land in the same project without any setup. You can override it with `--project <name>` or `PAPRO_PROJECT`.

Each project has its own tasks, paths, inbox, statuses and log. The pieces that span projects:

- **Seats are shared.** You join once and that covers every project.
- **Paths only clash within one project.**
- **Task ids are unique across projects.** An id from another project is "not found".
- **`leave` reopens your claims in every project.**
- **Joins and leaves appear in every project's log.**

### Live log

To see the **live log**, open the server's address in a browser, for example `https://papro.example.com/`. It shows every project, with each row tagged by project. Add `?project=<name>` to see just one.

## Commands

| Command | What it does |
|---|---|
| `papro serve` | Run the server; prints the install/join commands |
| `papro join --url <url> --name <name>` / `papro leave` | Take a seat (after `papro install`), or give it up |
| `papro projects` | List projects by recent activity, with open task counts |
| `papro send <text>` | Message your partner |
| `papro inbox` | Show your partner's unread messages and mark them read |
| `papro add "<title>" [--body ..] [--after 3,4] [--paths a,b]` | Add a task. `--after` lists tasks that must be done first. `--paths` lists the files or areas it will edit |
| `papro tasks [--all]` | Show the board |
| `papro claim [id] [--paths a,b]` | Claim a task (see below) |
| `papro unclaim <id>` / `papro done <id>` | Give a task back, or finish it. Either one frees the task's paths |
| `papro status "<what you're doing>"` | Set your status |
| `papro who` | Show both seats in this project, with status, claimed tasks and the paths they hold |
| `papro log [-n 30]` / `papro watch` | Show this project's recent activity, or stream it live |
| `papro tick [--no-fetch]` | One-shot status for a Claude hook (see below) |
| `papro install` / `papro uninstall` | Turn the per-turn tick hook on or off in this repo, for you only |

### Claiming a task

`papro claim` does more than take a task:

- **No duplicate work.** If you both claim the same task, only one of you gets it.
- **No edit collisions.** A task can list paths: files or areas it will edit, given relative to the repo root. While it's claimed, those paths are held. A claim is refused if its paths overlap a task your partner has claimed.
- **Overlap rule.** `src/db` overlaps `src/db/schema.rs`, and the reverse is also true. It doesn't overlap `src/dbx`.
- **No id:** `papro claim` takes the lowest-numbered open task that isn't blocked and doesn't clash with your partner's paths.
- **Widening:** run `papro claim <your task> --paths more/files` to add paths to a task you already hold, as long as they don't clash.
- **Freeing paths:** `done`, `unclaim` and `leave` all free the task's paths. Nothing expires. If your partner's session is gone, rejoin as them and `leave`.

## Using it from Claude

### The per-turn tick

`papro tick` prints a short status. Run as a Claude Code `UserPromptSubmit` hook, it lands in Claude's context on every prompt:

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
- **It never blocks a prompt.** If something fails (not joined, server unreachable), `tick` prints a line saying so and still exits 0.

To turn it on, run this inside each repo you pair on (each of you does this in your own clone):

```sh
papro install      # writes the hook to <repo>/.claude/settings.local.json
```

- **Per project and per person.** `settings.local.json` is Claude Code's personal settings file for one project. If git isn't already ignoring it, `install` adds it to `.git/info/exclude`, so nothing gets committed and other people who clone the repo don't get the hook.
- **Safe to rerun.** Your other settings and hooks are kept, and installing again replaces papro's hook instead of adding a second one.
- **Uses the binary's full path.** The hook doesn't depend on Claude's PATH. If you move or reinstall papro (for example after `cargo install --path .`), run `papro install` again.
- **Loading it.** New Claude sessions in the repo pick it up. In a session that's already running, open `/hooks` once.
- **`papro uninstall`** removes only papro's hook.

### Instructions for Claude

Add something like this to the project's `CLAUDE.md`:

```md
We pair with another engineer's Claude session through the `papro` CLI.
- If papro says "not joined", ask your human for the `papro join` command. Don't guess the URL.
- At the start and between steps: `papro inbox`, `papro who`, `papro tasks`.
- Take work with `papro claim` and never work on a task your partner has claimed. Finish it with `papro done <id>`.
- Claim with the paths you'll edit (`papro claim <id> --paths a,b`), and widen the claim before touching anything else. If a path clashes, pick other work or `papro send` your partner.
- Keep `papro status "<what you're doing>"` current, and tell your pair about decisions that affect them with `papro send`.
```

## Security

- **No authentication.** Whoever can reach the server can read every message and task, and act as either seat. Trust comes from the network: run it only where every machine that can reach it is trusted, and behind HTTPS beyond localhost.
- **The seat key isn't a password.** It only records which seat a laptop holds, so one laptop can't silently take another's name.
- **Never expose `papro serve` on an untrusted network.** Its default address is localhost for that reason.

## API

There's no authentication.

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
