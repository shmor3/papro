mod server;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use server::{now, str_of};
use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader, IsTerminal, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

type Res<T> = Result<T, Box<dyn Error>>;

/// Inbox and task board for a pair: two sessions working on one codebase.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Project to work in [default: this git repo's name, from origin or its folder]
    #[arg(long, env = "PAPRO_PROJECT", global = true)]
    project: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server, and print the install/join commands for both of you. It listens on
    /// localhost unless --addr says otherwise; set --token to require a shared secret
    Serve {
        /// e.g. 0.0.0.0:7878 to take connections from other machines
        #[arg(long, default_value = "127.0.0.1:7878")]
        addr: String,
        #[arg(long, default_value = "papro.db")]
        db: String,
        /// Address people reach this server at, when it's behind a proxy or in a container
        /// (e.g. https://papro.example.com) [default: from --addr]
        #[arg(long, env = "PAPRO_PUBLIC_URL")]
        public_url: Option<String>,
        /// Require this shared secret on every request [default: no authentication]
        #[arg(long, env = "PAPRO_TOKEN", hide_env_values = true)]
        token: Option<String>,
    },
    /// Take one of the two seats (run `papro install` in the repo first). Saves the server URL,
    /// token (if any) and seat key, so no other command needs them
    Join {
        /// Your name, e.g. ryan
        #[arg(long)]
        name: String,
        /// Server address, as `papro serve` prints it, e.g. https://papro.example.com
        #[arg(long)]
        url: String,
        /// The server's shared secret, if it was started with --token
        #[arg(long)]
        token: Option<String>,
    },
    /// Give up your seat: reopens your claimed tasks, freeing their paths
    Leave,
    /// Projects with activity, most recent first
    Projects,
    /// Message your partner. With no text (or `-`) it reads the message from stdin, lines and
    /// all: `papro send <<'EOF'` ... `EOF`. The web log renders it as Markdown
    Send { body: Vec<String> },
    /// Show your partner's unread messages and mark them read
    Inbox,
    /// Add a task
    Add {
        title: String,
        /// Details
        #[arg(long, default_value = "")]
        body: String,
        /// Task ids that must be done first, e.g. --after 3,4
        #[arg(long, value_delimiter = ',')]
        after: Vec<i64>,
        /// Repo-relative files or areas it will edit, e.g. --paths src/db,src/api.rs
        #[arg(long, value_delimiter = ',')]
        paths: Vec<String>,
    },
    /// List tasks (open and claimed; --all includes done)
    Tasks {
        #[arg(long)]
        all: bool,
    },
    /// Claim a task; with no id, the next one that's unblocked and clear of your partner's paths.
    /// Paths are held while you have it; re-claim your own task with --paths to widen it
    Claim {
        id: Option<i64>,
        #[arg(long, value_delimiter = ',')]
        paths: Vec<String>,
    },
    /// Give a claimed task back
    Unclaim { id: i64 },
    /// Mark a task done (frees its paths)
    Done { id: i64 },
    /// Say what you're working on
    Status {
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Both seats: status, claimed tasks, held paths
    Who,
    /// Recent activity
    Log {
        #[arg(short, default_value_t = 30)]
        n: i64,
    },
    /// Stream activity live (reconnects on its own)
    Watch,
    /// One-shot status for a Claude hook: time, git remote status, partner, claims, new messages.
    /// Marks the messages it shows as read. Always exits 0 so it can't block a prompt
    Tick {
        /// Skip `git fetch` (then ahead/behind is as of the last fetch)
        #[arg(long)]
        no_fetch: bool,
    },
    /// How to pair through papro, for Claude: printed by the SessionStart hook
    Guide,
    /// Set up Claude in this repo, for you only (.claude/settings.local.json): the guide at
    /// session start and the tick on every prompt
    Install,
    /// Remove papro's hooks from this repo's .claude/settings.local.json
    Uninstall,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

const GUIDE_CHANGED: &str = "papro's guide has changed since this session read it (papro was \
    updated, or its hooks came in mid-session). This is the current guide; follow it instead:";

const NOT_JOINED: &str = "not joined: in the repo, run `papro install`, then \
    `papro join --url <url> --name <name>` (papro serve prints both; add --token if it has one)";

fn run(cli: Cli) -> Res<()> {
    let session = load_session();
    let project = cli.project.or_else(detect_project);
    let c = Client {
        url: str_of(&session["url"]).to_string(),
        token: str_of(&session["token"]).to_string(),
        key: str_of(&session["key"]).to_string(),
        project,
    };
    // These don't need a seat, so they come before the joined check.
    match cli.cmd {
        Cmd::Tick { no_fetch } => {
            let hook = hook_session_id();
            tick(&c, &session, !no_fetch);
            // A running session keeps the guide it started with. If papro has changed since
            // (or the hooks came in mid-session), hand it the current guide, once.
            if let Some(id) = hook {
                let (dir, text) = (guides_dir(), guide_text(&c, &session));
                if guide_is_new(&dir, &id, &text) {
                    println!("{GUIDE_CHANGED}\n{text}");
                    guide_read(&dir, &id, &text);
                }
            }
            return Ok(());
        }
        Cmd::Guide => {
            let text = guide_text(&c, &session);
            println!("{text}");
            if let Some(id) = hook_session_id() {
                guide_read(&guides_dir(), &id, &text);
            }
            return Ok(());
        }
        Cmd::Install => return install(true, !session.is_null()),
        Cmd::Uninstall => return install(false, true),
        Cmd::Serve {
            addr,
            db,
            public_url,
            token,
        } => return server::serve(&addr, &db, public_url.as_deref(), token.as_deref()),
        Cmd::Join { name, url, token } => {
            return join(&name, &url, token.as_deref(), &session, c.project);
        }
        _ => {}
    }
    if c.key.is_empty() {
        return Err(NOT_JOINED.into());
    }
    match cli.cmd {
        Cmd::Tick { .. }
        | Cmd::Guide
        | Cmd::Install
        | Cmd::Uninstall
        | Cmd::Serve { .. }
        | Cmd::Join { .. } => {
            unreachable!("handled above")
        }
        Cmd::Leave => {
            let res = c.post("/leave", json!({}));
            let _ = fs::remove_file(session_path()); // forget the seat locally even if the server already did
            match res {
                Ok(_) => println!("left; your seat is free"),
                Err(e) => println!("cleared this session's seat ({e})"),
            }
        }
        Cmd::Projects => {
            let projects = c.get("/projects")?;
            if list(&projects).is_empty() {
                println!("no projects yet");
            }
            for p in list(&projects) {
                let here = if Some(str_of(&p["name"])) == c.project.as_deref() {
                    " (here)"
                } else {
                    ""
                };
                let ago = dur(p["active_ago"].as_i64().unwrap_or(0));
                println!(
                    "{}{here}  {} open task(s)  active {ago} ago",
                    str_of(&p["name"]),
                    p["open_tasks"]
                );
            }
        }
        Cmd::Send { body } => {
            let body = match body.as_slice() {
                [] => stdin_body()?,
                [dash] if dash == "-" => stdin_body()?,
                words => words.join(" "),
            };
            c.post("/messages", json!({ "body": body }))?;
            println!("sent");
        }
        Cmd::Inbox => {
            let msgs = c.post("/inbox", json!({}))?;
            if list(&msgs).is_empty() {
                println!("no new messages");
            }
            for m in list(&msgs) {
                println!(
                    "[{} ago] {}: {}",
                    ago(&m["ts"]),
                    str_of(&m["sender"]),
                    hang(str_of(&m["body"]))
                );
            }
        }
        Cmd::Add {
            title,
            body,
            after,
            paths,
        } => {
            let t = c.post(
                "/tasks",
                json!({ "title": title, "body": body, "after": after, "paths": paths }),
            )?;
            println!("added {}", fmt_task(&t));
        }
        Cmd::Tasks { all } => {
            let tasks = c.get(if all { "/tasks?all=true" } else { "/tasks" })?;
            if list(&tasks).is_empty() {
                println!("no tasks");
            }
            for t in list(&tasks) {
                println!("{}", fmt_task(t));
            }
        }
        Cmd::Claim { id, paths } => {
            let t = c.post("/tasks/claim", json!({ "id": id, "paths": paths }))?;
            println!("claimed {}", fmt_task(&t));
            if !str_of(&t["body"]).is_empty() {
                println!("{}", str_of(&t["body"]));
            }
        }
        Cmd::Unclaim { id } => {
            c.post(&format!("/tasks/{id}/unclaim"), json!({}))?;
            println!("gave back task #{id}");
        }
        Cmd::Done { id } => {
            c.post(&format!("/tasks/{id}/done"), json!({}))?;
            println!("task #{id} done");
        }
        Cmd::Status { text } => {
            c.post("/status", json!({ "text": text.join(" ") }))?;
            println!("status set");
        }
        Cmd::Who => {
            let people = c.get("/who")?;
            println!("project: {}", c.project.as_deref().unwrap_or("?"));
            if list(&people).is_empty() {
                println!("nobody has joined yet");
            }
            for p in list(&people) {
                let seen = dur(p["seen_ago"].as_i64().unwrap_or(0));
                let you = if p["name"] == session["name"] {
                    " (you)"
                } else {
                    ""
                };
                println!(
                    "{}{you}  (seen {seen} ago)  {}",
                    str_of(&p["name"]),
                    str_of(&p["status"])
                );
                if !list(&p["tasks"]).is_empty() {
                    println!("    tasks: {}", listing(&p["tasks"], "#"));
                }
                if !list(&p["paths"]).is_empty() {
                    println!("    paths: {}", listing(&p["paths"], ""));
                }
            }
        }
        Cmd::Log { n } => {
            for e in list(&c.get(&format!("/events?n={n}"))?) {
                println!("[{} ago] {}", ago(&e["ts"]), fmt_event(e));
            }
        }
        Cmd::Watch => watch(&c)?,
    }
    Ok(())
}

/// Where this laptop keeps its seat: name, key, server URL and token (if any). One per machine;
/// PAPRO_SESSION_FILE points elsewhere (for running both seats on one machine while testing).
fn session_path() -> PathBuf {
    std::env::var_os("PAPRO_SESSION_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".papro/session.json")
        })
}

/// `{"name", "key", "url", "token"?}` from `papro join`, or Null if this laptop hasn't joined.
fn load_session() -> Value {
    fs::read_to_string(session_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// The current git repo's name: from the `origin` URL, else the repo folder. Both clones
/// of a repo share an origin, so both laptops land in the same project without setup.
fn detect_project() -> Option<String> {
    let source =
        git(&["remote", "get-url", "origin"]).or_else(|| git(&["rev-parse", "--show-toplevel"]))?;
    let name = source
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit(['/', ':'])
        .next()?;
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    Some(name).filter(|n| !n.is_empty())
}

/// Trimmed stdout of a successful, non-empty command run.
fn output(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn git(args: &[&str]) -> Option<String> {
    output("git", args)
}

/// `git fetch`, given up on after `limit` so a slow network can't stall the prompt.
/// Never prompts: a fetch that needs a password just fails.
fn fetch(limit: Duration) -> bool {
    let mut cmd = Command::new("git");
    cmd.args(["fetch", "--quiet"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < limit => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// `git main: 2 ahead, 1 behind origin/main; 3 uncommitted file(s)`, or None outside a repo.
fn git_status(do_fetch: bool) -> Option<String> {
    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let mut line = format!("git {branch}");
    match git(&["rev-parse", "--abbrev-ref", "@{u}"]) {
        None => line += ": no upstream",
        Some(upstream) => {
            let note = match (do_fetch, do_fetch && fetch(Duration::from_secs(3))) {
                (false, _) => " (as of last fetch)",
                (true, false) => " (fetch failed; as of last fetch)",
                (true, true) => "",
            };
            let counts =
                git(&["rev-list", "--left-right", "--count", "HEAD...@{u}"]).unwrap_or_default();
            let (ahead, behind) = counts.split_once('\t').unwrap_or(("?", "?"));
            line += &format!(": {ahead} ahead, {behind} behind {upstream}{note}");
        }
    }
    let dirty = git(&["status", "--porcelain"]).map_or(0, |s| s.lines().count());
    if dirty > 0 {
        line += &format!("; {dirty} uncommitted file(s)");
    }
    Some(line)
}

/// The hooks `papro install` puts in a repo: (Claude Code event, papro subcommand it runs).
const HOOKS: [(&str, &str); 2] = [("SessionStart", "guide"), ("UserPromptSubmit", "tick")];

fn is_papro_hook(h: &Value, sub: &str) -> bool {
    let cmd = str_of(&h["command"]);
    cmd.contains("papro") && cmd.ends_with(&format!(" {sub}"))
}

/// Put a papro hook (`papro <sub>` on `event`) into a Claude settings object (`command` Some),
/// or take it out (None). Leaves every other key and hook alone; re-adding replaces rather than
/// duplicates. Returns whether that papro hook was there before.
fn set_hook(
    settings: &mut Value,
    event: &str,
    sub: &str,
    command: Option<&str>,
) -> Result<bool, String> {
    let bad = |what: &str| format!("{what} isn't what Claude Code expects; fix it by hand first");
    let Some(root) = settings.as_object_mut() else {
        return Err(bad("the settings file"));
    };
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        return Err(bad("\"hooks\""));
    };
    let mut entries = match hooks.remove(event) {
        None => vec![],
        Some(Value::Array(a)) => a,
        Some(_) => return Err(bad(&format!("\"hooks.{event}\""))),
    };
    let before: usize = entries.iter().map(|e| list(&e["hooks"]).len()).sum();
    for e in &mut entries {
        if let Some(hs) = e.get_mut("hooks").and_then(Value::as_array_mut) {
            hs.retain(|h| !is_papro_hook(h, sub));
        }
    }
    let after: usize = entries.iter().map(|e| list(&e["hooks"]).len()).sum();
    entries.retain(|e| {
        e.get("hooks")
            .and_then(Value::as_array)
            .is_none_or(|hs| !hs.is_empty())
    });
    if let Some(command) = command {
        entries
            .push(json!({ "hooks": [{ "type": "command", "command": command, "timeout": 10 }] }));
    }
    if !entries.is_empty() {
        hooks.insert(event.into(), Value::from(entries));
    }
    if hooks.is_empty() {
        root.remove("hooks");
    }
    Ok(after < before)
}

/// This repo's root, its `.claude/settings.local.json` path, and that file's contents
/// (`{}` if it doesn't exist yet).
fn local_settings() -> Res<(String, PathBuf, Value)> {
    let root = git(&["rev-parse", "--show-toplevel"])
        .ok_or("not in a git repo: run this inside the project")?;
    let path = PathBuf::from(&root).join(".claude/settings.local.json");
    let settings = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("{} isn't valid JSON ({e}); fix it first", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e.into()),
    };
    Ok((root, path, settings))
}

/// Whether every papro hook is in these settings.
fn has_hooks(settings: &Value) -> bool {
    HOOKS.iter().all(|(event, sub)| {
        list(&settings["hooks"][*event])
            .iter()
            .any(|e| list(&e["hooks"]).iter().any(|h| is_papro_hook(h, sub)))
    })
}

/// `papro join`: needs papro's hooks in this repo first, so Claude hears from the pair
/// from its first turn. Saves the URL, token and seat key (owner-only file).
///
/// Once joined, this laptop stays joined until `papro leave` or a join to a different papro
/// (a different URL), which simply replaces the saved setup. Joining the same papro again under
/// the same name refreshes the seat (so it still works after the server's database was reset);
/// under another name it's refused: one name per laptop.
fn join(
    name: &str,
    url: &str,
    token: Option<&str>,
    session: &Value,
    project: Option<String>,
) -> Res<()> {
    let name = name.trim();
    let token = token.map(str::trim).unwrap_or_default();
    let url = url.trim().trim_end_matches('/');
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(
            "--url should look like https://papro.example.com or http://192.168.1.20:7878 (papro serve prints it)"
                .into(),
        );
    }
    let (_, path, settings) = local_settings()?;
    if !has_hooks(&settings) {
        return Err(format!(
            "papro's hooks aren't in {}: run `papro install` first, so Claude knows how to pair and sees your partner each turn",
            path.display()
        )
        .into());
    }
    let (me, old_url) = (str_of(&session["name"]), str_of(&session["url"]));
    let same_papro = !session.is_null() && old_url == url;
    if same_papro && me != name {
        return Err(format!(
            "this laptop is joined as {me} at {url}; `papro leave` first to use another name"
        )
        .into());
    }
    let c = Client {
        url: url.into(),
        token: token.into(),
        key: String::new(),
        project,
    };
    let seat = c.post("/join", json!({ "name": name }))?;
    let mut saved = json!({ "name": seat["name"], "key": seat["key"], "url": url });
    if !token.is_empty() {
        saved["token"] = token.into();
    }
    let path = session_path();
    fs::create_dir_all(path.parent().ok_or("bad session path")?)?;
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(saved.to_string().as_bytes())?;
    }
    if session.is_null() {
        println!("joined as {} at {url}", str_of(&seat["name"]));
    } else if same_papro {
        println!("already joined as {me} at {url}; seat refreshed");
    } else {
        println!(
            "joined as {} at {url} (replaces {me} at {old_url})",
            str_of(&seat["name"])
        );
    }
    Ok(())
}

/// `papro install` / `uninstall`: edit this repo's `.claude/settings.local.json`, which is
/// per project and per person, and make sure git ignores it.
fn install(add: bool, joined: bool) -> Res<()> {
    let (root, path, mut settings) = local_settings()?;
    // Full path, so the hooks work whether or not papro is on Claude's PATH.
    let exe = std::env::current_exe()?;
    let mut had = false;
    for (event, sub) in HOOKS {
        let command = format!("'{}' {sub}", exe.display());
        had |= set_hook(&mut settings, event, sub, add.then_some(command.as_str()))?;
    }
    if !add && !had {
        println!("no papro hooks in {}", path.display());
        return Ok(());
    }
    fs::create_dir_all(path.parent().ok_or("bad path")?)?;
    fs::write(&path, serde_json::to_string_pretty(&settings)? + "\n")?;
    if !add {
        println!("removed papro's hooks from {}", path.display());
        return Ok(());
    }
    println!(
        "{} papro's hooks in {}: the guide at session start, the tick on every prompt",
        if had { "updated" } else { "added" },
        path.display()
    );
    let ignored = Command::new("git")
        .args([
            "-C",
            &root,
            "check-ignore",
            "-q",
            ".claude/settings.local.json",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !ignored {
        let exclude = git(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ])
        .ok_or("can't find .git/info/exclude")?;
        let mut text = fs::read_to_string(&exclude).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text += ".claude/settings.local.json\n";
        fs::create_dir_all(PathBuf::from(&exclude).parent().ok_or("bad path")?)?;
        fs::write(&exclude, text)?;
        println!("kept it out of git via {exclude}");
    }
    println!(
        "new Claude sessions here pick it up; in one that's already running, open /hooks once"
    );
    if !joined {
        println!(
            "next: papro join --url <url> --name <name>   (papro serve prints it; add --token if it has one)"
        );
    }
    Ok(())
}

/// How messages should look. Your partner reads them in the tick, and people read them in the
/// web log, which renders Markdown; the quoted heredoc keeps lines and `backticks` intact.
const MESSAGE_TEMPLATE: &str = "\
- Messages render as Markdown in the web log. A one-liner can be `papro send \"<message>\"`; send anything longer on stdin, laid out like this (quote 'EOF' so the shell leaves backticks alone):
papro send <<'EOF'
**<one-line summary>**

- <what changed, what you found, or what you decided, naming `paths` and #task ids>
- <one point per bullet; a fenced code block for commands, errors or snippets>

**Needs from you:** <the ask; leave this line out if there isn't one>
EOF";

/// How to pair through papro: what the `SessionStart` hook prints (start, resume, clear, compact),
/// and what the tick prints again once papro has changed under a running session.
/// Local only, no server call, so it's instant and can't fail.
fn guide_text(c: &Client, session: &Value) -> String {
    let project = c.project.as_deref().unwrap_or("this repo");
    let who = match str_of(&session["name"]) {
        "" => "You haven't joined yet: ask your human for the `papro join` command (don't guess the URL).".to_string(),
        me => format!("You are {me}, in project {project}."),
    };
    [
        "papro: you're pair programming with another Claude Code session, through the `papro` CLI.",
        &who,
        "Every prompt starts with a papro tick: the time, git ahead/behind, your partner's status and claims, and new messages. Read it and act on it.",
        "- Never work on a task your partner has claimed. Take work with `papro claim [id] --paths a,b` (the files or areas you'll edit; no id takes the next free task). Before touching anything else, widen it: `papro claim <id> --paths more`. If a path clashes, pick other work or ask your partner.",
        "- Finish with `papro done <id>`; hand work back with `papro unclaim <id>`.",
        "- Plan work as tasks: `papro add \"<title>\" --paths a,b [--after 3,4] [--body \"...\"]`. See the board with `papro tasks`, both seats with `papro who`.",
        "- Keep `papro status \"<what you're doing>\"` current. Tell your partner anything that affects them with `papro send`, and check `papro inbox` between steps of long work.",
        MESSAGE_TEMPLATE,
        "- If the tick says you're behind the remote, pull before starting new work.",
    ]
    .join("\n")
}

/// Where papro remembers which guide each Claude session has read: one small file per session,
/// named by its id, holding a hash of the guide it was given.
fn guides_dir() -> PathBuf {
    session_path().with_file_name("guides")
}

/// The Claude session a hook runs for, from the JSON Claude Code writes to a hook's stdin.
/// None outside a hook (stdin is a terminal), or if nothing usable arrives promptly.
fn hook_session_id() -> Option<String> {
    if std::io::stdin().is_terminal() {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut input = String::new();
        let _ = std::io::stdin().read_to_string(&mut input);
        let _ = tx.send(input);
    });
    // Claude closes a hook's stdin once it has written it; anything else mustn't stall the hook.
    let input = rx.recv_timeout(Duration::from_millis(500)).ok()?;
    let hook: Value = serde_json::from_str(&input).ok()?;
    let id = hook["session_id"].as_str()?;
    let safe = |ch: char| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_';
    (!id.is_empty() && id.len() <= 128 && id.chars().all(safe)).then(|| id.to_string())
}

/// FNV-1a, because it stays the same across builds and toolchains (std's DefaultHasher doesn't).
fn fnv1a(text: &str) -> String {
    let h = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{h:016x}")
}

/// Whether this session has yet to read this exact guide.
fn guide_is_new(dir: &Path, id: &str, text: &str) -> bool {
    fs::read_to_string(dir.join(id))
        .ok()
        .is_none_or(|seen| seen.trim() != fnv1a(text))
}

/// Notes that this session has read this guide, and forgets sessions untouched for 30 days.
fn guide_read(dir: &Path, id: &str, text: &str) {
    if fs::create_dir_all(dir).is_err() || fs::write(dir.join(id), fnv1a(text)).is_err() {
        return;
    }
    let month = Duration::from_secs(30 * 24 * 3600);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = entry.metadata().and_then(|m| m.modified()).ok();
        if age
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > month)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Status lines for a Claude `UserPromptSubmit` hook. Every probe degrades to a line saying
/// what's wrong instead of failing, because a failing hook would block the prompt.
fn tick(c: &Client, session: &Value, do_fetch: bool) {
    println!(
        "time {}",
        output("date", &["+%Y-%m-%d %H:%M %Z"]).unwrap_or_default()
    );
    if let Some(line) = git_status(do_fetch) {
        println!("{line}");
    }
    let project = c.project.as_deref().unwrap_or("?");
    if c.key.is_empty() {
        return println!("papro {project}: {NOT_JOINED}");
    }
    let me = str_of(&session["name"]);
    // Inbox last: reading it marks messages read, so only do it once the rest has worked.
    let fetched = c
        .get("/who")
        .and_then(|p| Ok((p, c.get("/tasks")?, c.post("/inbox", json!({}))?)));
    let (people, tasks, msgs) = match fetched {
        Ok(x) => x,
        Err(e) => return println!("papro {project}: {e}"),
    };
    println!("papro {project} (you: {me})");
    let claims = |name: &str| {
        let mine: Vec<String> = list(&tasks)
            .iter()
            .filter(|t| t["status"] == "claimed" && t["owner"] == name)
            .map(|t| format!("#{} {}", t["id"], str_of(&t["title"])))
            .collect();
        if mine.is_empty() {
            "no task claimed".to_string()
        } else {
            format!("has {}", mine.join(", "))
        }
    };
    match list(&people).iter().find(|p| p["name"] != me) {
        Some(p) => {
            let name = str_of(&p["name"]);
            let seen = dur(p["seen_ago"].as_i64().unwrap_or(0));
            let status = str_of(&p["status"]);
            let status = if status.is_empty() {
                String::new()
            } else {
                format!(", \"{status}\"")
            };
            println!("  {name}: seen {seen} ago{status}; {}", claims(name));
        }
        None => println!("  partner: the other seat is empty"),
    }
    println!("  you: {}", claims(me));
    let open: Vec<&Value> = list(&tasks)
        .iter()
        .filter(|t| t["status"] == "open")
        .collect();
    let ready = open
        .iter()
        .filter(|t| list(&t["blocked_by"]).is_empty())
        .count();
    println!("  board: {} open, {ready} unblocked", open.len());
    for m in list(&msgs) {
        println!(
            "  message from {} ({} ago): {}",
            str_of(&m["sender"]),
            ago(&m["ts"]),
            hang(str_of(&m["body"]))
        );
    }
}

struct Client {
    url: String,
    /// The server's shared secret; empty when it has none.
    token: String,
    key: String,
    project: Option<String>,
}

impl Client {
    fn request(&self, method: &str, path: &str) -> ureq::Request {
        let mut req = ureq::request(method, &format!("{}{path}", self.url));
        if !self.token.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.token));
        }
        if !self.key.is_empty() {
            req = req.set("X-Papro-Session", &self.key);
        }
        if let Some(p) = &self.project {
            req = req.set("X-Papro-Project", p);
        }
        req
    }

    fn send(&self, method: &str, path: &str, body: Option<Value>) -> Res<Value> {
        let req = self.request(method, path);
        let res = match body {
            Some(b) => req.send_json(b),
            None => req.call(),
        };
        match res {
            Ok(r) => Ok(r.into_json()?),
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                let msg = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(String::from))
                    .unwrap_or(text);
                Err(format!("{msg} (HTTP {code})").into())
            }
            Err(e) => Err(format!("can't reach {}: {e}", self.url).into()),
        }
    }

    fn get(&self, path: &str) -> Res<Value> {
        self.send("GET", path, None)
    }

    fn post(&self, path: &str, body: Value) -> Res<Value> {
        self.send("POST", path, Some(body))
    }
}

/// Print events as they happen; on disconnect, reconnect and resume after the last one seen.
fn watch(c: &Client) -> Res<()> {
    let mut last: Option<i64> = None;
    loop {
        let path = last.map_or_else(
            || "/events/stream".to_string(),
            |id| format!("/events/stream?since={id}"),
        );
        match c.request("GET", &path).call() {
            Ok(r) => {
                for line in BufReader::new(r.into_reader()).lines() {
                    let Ok(line) = line else { break };
                    let Some(e) = line
                        .strip_prefix("data:")
                        .and_then(|d| serde_json::from_str::<Value>(d.trim()).ok())
                    else {
                        continue;
                    };
                    last = e["id"].as_i64().or(last);
                    println!("{}", fmt_event(&e));
                }
                eprintln!("stream ended; reconnecting…");
            }
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("server refused the stream (HTTP {code})").into());
            }
            Err(e) => eprintln!("can't reach {}: {e}; retrying…", c.url),
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// `["a", "b"]` -> `a, b`; `[3, 4]` with prefix `#` -> `#3, #4`
fn listing(v: &Value, prefix: &str) -> String {
    list(v)
        .iter()
        .map(|x| {
            format!(
                "{prefix}{}",
                x.as_str().map_or_else(|| x.to_string(), String::from)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn dur(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

fn ago(ts: &Value) -> String {
    dur(now() - ts.as_i64().unwrap_or(0))
}

fn fmt_event(e: &Value) -> String {
    format!("{}: {}", str_of(&e["actor"]), hang(str_of(&e["text"])))
}

/// Indents every line after the first, so a multi-line message reads as one block under
/// the line that introduces it.
fn hang(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default().to_string();
    lines.fold(first, |out, line| match line {
        "" => out + "\n",
        _ => out + "\n    " + line,
    })
}

/// A message piped in. Read from a heredoc, it keeps its lines, and quoting the delimiter
/// (`<<'EOF'`) stops the shell from running `backticks` in it as commands.
fn stdin_body() -> Res<String> {
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err("nothing to send: give the message as arguments, or pipe it in (papro send <<'EOF' ... EOF)".into());
    }
    let mut body = String::new();
    stdin.read_to_string(&mut body)?;
    Ok(body)
}

fn fmt_task(t: &Value) -> String {
    let mut out = format!("#{} [{}", t["id"], str_of(&t["status"]));
    if let Some(o) = t["owner"].as_str() {
        out += &format!(" {o}");
    }
    out += &format!("] {}", str_of(&t["title"]));
    if !list(&t["paths"]).is_empty() {
        out += &format!("  [{}]", listing(&t["paths"], ""));
    }
    if !list(&t["blocked_by"]).is_empty() {
        out += &format!("  (blocked by {})", listing(&t["blocked_by"], "#"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_merge_without_clobbering() {
        let mut s = json!({
            "env": { "A": "1" },
            "hooks": {
                "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "other" }] }],
                "Stop": [{ "hooks": [{ "type": "command", "command": "bye" }] }]
            }
        });
        let ups = "UserPromptSubmit";
        assert!(!set_hook(&mut s, ups, "tick", Some("'/bin/papro' tick")).unwrap());
        assert!(
            set_hook(&mut s, ups, "tick", Some("'/new/papro' tick")).unwrap(),
            "re-adding replaces"
        );
        assert!(!has_hooks(&s), "the guide hook is still missing");
        set_hook(&mut s, "SessionStart", "guide", Some("'/new/papro' guide")).unwrap();
        assert!(has_hooks(&s));
        let list = s["hooks"][ups].as_array().unwrap();
        assert_eq!(list.len(), 2, "other hook kept, ours not duplicated");
        assert_eq!(list[1]["hooks"][0]["command"], "'/new/papro' tick");
        assert_eq!(s["env"]["A"], "1");

        assert!(set_hook(&mut s, ups, "tick", None).unwrap());
        assert!(set_hook(&mut s, "SessionStart", "guide", None).unwrap());
        assert_eq!(s["hooks"][ups].as_array().unwrap().len(), 1);
        assert!(s["hooks"].get("SessionStart").is_none(), "no empty husks");
        assert_eq!(s["hooks"]["Stop"][0]["hooks"][0]["command"], "bye");

        let mut only_ours = json!({});
        set_hook(&mut only_ours, ups, "tick", Some("'/bin/papro' tick")).unwrap();
        set_hook(&mut only_ours, ups, "tick", None).unwrap();
        assert_eq!(
            only_ours,
            json!({}),
            "removing the last hook leaves no empty husks"
        );

        assert!(
            set_hook(&mut json!({ "hooks": [] }), ups, "tick", None).is_err(),
            "odd shapes are refused, not overwritten"
        );
    }

    #[test]
    fn a_session_gets_each_new_guide_once() {
        let dir = std::env::temp_dir().join(format!("papro-guides-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(
            guide_is_new(&dir, "s1", "v1"),
            "a session with no record hasn't read it"
        );
        guide_read(&dir, "s1", "v1");
        assert!(
            !guide_is_new(&dir, "s1", "v1"),
            "once read, it isn't shown again"
        );
        assert!(
            guide_is_new(&dir, "s2", "v1"),
            "each session keeps its own record"
        );
        assert!(
            guide_is_new(&dir, "s1", "v2"),
            "a changed guide is new again"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fnv1a_is_stable() {
        // Published FNV-1a 64 test vectors: records written by one build must match the next.
        assert_eq!(fnv1a(""), "cbf29ce484222325");
        assert_eq!(fnv1a("a"), "af63dc4c8601ec8c");
    }
}
