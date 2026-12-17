mod server;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use server::{now, str_of};
use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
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
    /// Run the server on this laptop. Makes (and keeps) the token, and prints the exact
    /// install/join commands for both of you
    Serve {
        #[arg(long, default_value = "0.0.0.0:7878")]
        addr: String,
        #[arg(long, default_value = "papro.db")]
        db: String,
        /// Address people reach this server at, when it's behind a proxy or in a container
        /// (e.g. https://papro.example.com) [default: this laptop's LAN address]
        #[arg(long, env = "PAPRO_PUBLIC_URL")]
        public_url: Option<String>,
        /// Don't print the token at startup (e.g. where logs are shared); `papro token` prints it
        #[arg(long, env = "PAPRO_HIDE_TOKEN")]
        hide_token: bool,
    },
    /// Print the join command (with the token) for a server's database
    Token {
        #[arg(long, default_value = "papro.db")]
        db: String,
        /// Address people reach the server at
        #[arg(long, env = "PAPRO_PUBLIC_URL")]
        public_url: Option<String>,
    },
    /// Take one of the two seats (run `papro install` in the repo first). Saves the server
    /// URL, token and seat key, so no other command needs them
    Join {
        /// Your name, e.g. ryan
        #[arg(long)]
        name: String,
        /// Server address, as `papro serve` prints it, e.g. http://192.168.1.20:7878
        #[arg(long)]
        url: String,
        /// Shared token, as `papro serve` prints it
        #[arg(long)]
        token: String,
    },
    /// Give up your seat: reopens your claimed tasks, freeing their paths
    Leave,
    /// Projects with activity, most recent first
    Projects,
    /// Message your partner
    Send {
        #[arg(required = true, num_args = 1..)]
        body: Vec<String>,
    },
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
    /// Turn on the per-turn tick hook in this repo, for you only (.claude/settings.local.json)
    Install,
    /// Remove papro's tick hook from this repo's .claude/settings.local.json
    Uninstall,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

const NOT_JOINED: &str = "not joined: in the repo, run `papro install`, then \
    `papro join --url <url> --token <token> --name <name>` (papro serve prints both)";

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
            tick(&c, &session, !no_fetch);
            return Ok(());
        }
        Cmd::Install => return install(true, !session.is_null()),
        Cmd::Uninstall => return install(false, true),
        Cmd::Serve {
            addr,
            db,
            public_url,
            hide_token,
        } => {
            return server::serve(&addr, &db, public_url.as_deref(), hide_token);
        }
        Cmd::Token { db, public_url } => return server::print_token(&db, public_url.as_deref()),
        Cmd::Join { name, url, token } => return join(&name, &url, &token, &session, c.project),
        _ => {}
    }
    if c.key.is_empty() {
        return Err(NOT_JOINED.into());
    }
    match cli.cmd {
        Cmd::Tick { .. }
        | Cmd::Install
        | Cmd::Uninstall
        | Cmd::Serve { .. }
        | Cmd::Token { .. }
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
            c.post("/messages", json!({ "body": body.join(" ") }))?;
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
                    str_of(&m["body"])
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

/// Where this laptop keeps its seat: name, key, server URL and token. One per machine;
/// PAPRO_SESSION_FILE points elsewhere (for running both seats on one machine while testing).
fn session_path() -> PathBuf {
    std::env::var_os("PAPRO_SESSION_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".papro/session.json")
        })
}

/// `{"name", "key", "url", "token"}` from `papro join`, or Null if this laptop hasn't joined.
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

fn is_tick_hook(h: &Value) -> bool {
    let cmd = str_of(&h["command"]);
    cmd.contains("papro") && cmd.ends_with(" tick")
}

/// Put papro's tick hook into a Claude settings object (`command` Some), or take it out (None).
/// Leaves every other key and hook alone; re-adding replaces rather than duplicates.
/// Returns whether a papro hook was there before.
fn set_tick_hook(settings: &mut Value, command: Option<&str>) -> Result<bool, String> {
    let bad = |what: &str| format!("{what} isn't what Claude Code expects; fix it by hand first");
    let Some(root) = settings.as_object_mut() else {
        return Err(bad("the settings file"));
    };
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        return Err(bad("\"hooks\""));
    };
    let mut entries = match hooks.remove("UserPromptSubmit") {
        None => vec![],
        Some(Value::Array(a)) => a,
        Some(_) => return Err(bad("\"hooks.UserPromptSubmit\"")),
    };
    let before: usize = entries.iter().map(|e| list(&e["hooks"]).len()).sum();
    for e in &mut entries {
        if let Some(hs) = e.get_mut("hooks").and_then(Value::as_array_mut) {
            hs.retain(|h| !is_tick_hook(h));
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
        hooks.insert("UserPromptSubmit".into(), Value::from(entries));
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

fn has_tick_hook(settings: &Value) -> bool {
    list(&settings["hooks"]["UserPromptSubmit"])
        .iter()
        .any(|e| list(&e["hooks"]).iter().any(is_tick_hook))
}

/// `papro join`: needs the tick hook in this repo first, so Claude hears from the pair
/// from its first turn. Saves URL, token and seat key (owner-only file: it holds the token).
///
/// Once joined, this laptop stays joined until `papro leave` or a join to a *different* papro.
/// A papro is its URL plus its token (each new database makes a new token), so a new server,
/// a reset database or a changed host address all count as different and simply replace the
/// saved setup. Re-joining the same papro is a no-op under the same name, refused under another.
fn join(name: &str, url: &str, token: &str, session: &Value, project: Option<String>) -> Res<()> {
    let (name, token) = (name.trim(), token.trim());
    let url = url.trim().trim_end_matches('/');
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(
            "--url should look like http://192.168.1.20:7878 (papro serve prints it)".into(),
        );
    }
    let (_, path, settings) = local_settings()?;
    if !has_tick_hook(&settings) {
        return Err(format!(
            "no papro hook in {}: run `papro install` first, so Claude sees your partner each turn",
            path.display()
        )
        .into());
    }
    let (me, old_url) = (str_of(&session["name"]), str_of(&session["url"]));
    if !session.is_null() && old_url == url && str_of(&session["token"]) == token {
        if me == name {
            println!("already joined as {me} at {url}; nothing to change");
            return Ok(());
        }
        return Err(format!(
            "this laptop is joined as {me} at {url}; `papro leave` first to use another name"
        )
        .into());
    }
    let c = Client {
        url: url.into(),
        token: token.trim().into(),
        key: String::new(),
        project,
    };
    let seat = c.post("/join", json!({ "name": name }))?;
    let saved = json!({ "name": seat["name"], "key": seat["key"], "url": url, "token": c.token });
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
    // Full path, so the hook works whether or not papro is on Claude's PATH.
    let command = format!("'{}' tick", std::env::current_exe()?.display());
    let had = set_tick_hook(&mut settings, add.then_some(command.as_str()))?;
    if !add && !had {
        println!("no papro hook in {}", path.display());
        return Ok(());
    }
    fs::create_dir_all(path.parent().ok_or("bad path")?)?;
    fs::write(&path, serde_json::to_string_pretty(&settings)? + "\n")?;
    if !add {
        println!("removed the papro tick hook from {}", path.display());
        return Ok(());
    }
    println!(
        "{} the papro tick hook in {}",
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
            "next: papro join --url <url> --token <token> --name <name>   (papro serve prints it)"
        );
    }
    Ok(())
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
            str_of(&m["body"])
        );
    }
}

struct Client {
    url: String,
    token: String,
    key: String,
    project: Option<String>,
}

impl Client {
    fn request(&self, method: &str, path: &str) -> ureq::Request {
        let mut req = ureq::request(method, &format!("{}{path}", self.url))
            .set("Authorization", &format!("Bearer {}", self.token));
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
    format!("{}: {}", str_of(&e["actor"]), str_of(&e["text"]))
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
    fn tick_hook_merges_without_clobbering() {
        let mut s = json!({
            "env": { "A": "1" },
            "hooks": {
                "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "other" }] }],
                "Stop": [{ "hooks": [{ "type": "command", "command": "bye" }] }]
            }
        });
        assert!(!set_tick_hook(&mut s, Some("'/bin/papro' tick")).unwrap());
        assert!(
            set_tick_hook(&mut s, Some("'/new/papro' tick")).unwrap(),
            "re-adding replaces"
        );
        let ups = s["hooks"]["UserPromptSubmit"].as_array().unwrap();
        assert_eq!(ups.len(), 2, "other hook kept, ours not duplicated");
        assert_eq!(ups[1]["hooks"][0]["command"], "'/new/papro' tick");
        assert_eq!(s["env"]["A"], "1");

        assert!(set_tick_hook(&mut s, None).unwrap());
        assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);
        assert_eq!(s["hooks"]["Stop"][0]["hooks"][0]["command"], "bye");

        let mut only_ours = json!({});
        set_tick_hook(&mut only_ours, Some("'/bin/papro' tick")).unwrap();
        set_tick_hook(&mut only_ours, None).unwrap();
        assert_eq!(
            only_ours,
            json!({}),
            "removing the last hook leaves no empty husks"
        );

        assert!(
            set_tick_hook(&mut json!({ "hooks": [] }), None).is_err(),
            "odd shapes are refused, not overwritten"
        );
    }
}
