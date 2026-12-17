mod server;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use server::{now, str_of};
use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    thread,
    time::Duration,
};

type Res<T> = Result<T, Box<dyn Error>>;

/// Inbox and task board for a pair: two sessions working on one codebase.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Server address
    #[arg(long, env = "PAPRO_URL", default_value = "http://127.0.0.1:7878", global = true)]
    url: String,
    /// Shared secret; the server requires it on every request
    #[arg(long, env = "PAPRO_TOKEN", global = true, hide_env_values = true)]
    token: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server (on one laptop)
    Serve {
        #[arg(long, default_value = "0.0.0.0:7878")]
        addr: String,
        #[arg(long, default_value = "papro.db")]
        db: String,
    },
    /// Take one of the two seats under a name you pick (once per session)
    Join { name: String },
    /// Give up your seat: reopens your claimed tasks, freeing their paths
    Leave,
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
    /// Who's around, what they're doing, what they hold
    Who,
    /// Recent activity
    Log {
        #[arg(short, default_value_t = 30)]
        n: i64,
    },
    /// Stream activity live (reconnects on its own)
    Watch,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Res<()> {
    let token = cli.token.filter(|t| !t.is_empty()).ok_or("PAPRO_TOKEN is not set")?;
    let session = load_session();
    let c = Client {
        url: cli.url.trim_end_matches('/').to_string(),
        token,
        key: str_of(&session["key"]).to_string(),
    };
    match cli.cmd {
        Cmd::Serve { addr, db } => return server::serve(&addr, &db, &c.token),
        Cmd::Join { name } => {
            if !session.is_null() {
                let me = str_of(&session["name"]);
                return Err(format!("this session already joined as {me}; `papro leave` first").into());
            }
            let s = c.post("/join", json!({ "name": name }))?;
            let path = session_path();
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&path, s.to_string())?;
            println!("joined as {}", str_of(&s["name"]));
        }
        Cmd::Leave => {
            let res = c.post("/leave", json!({}));
            let _ = fs::remove_file(session_path()); // forget the seat locally even if the server already did
            match res {
                Ok(_) => println!("left; your seat is free"),
                Err(e) => println!("cleared this session's seat ({e})"),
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
                println!("[{} ago] {}: {}", ago(&m["ts"]), str_of(&m["sender"]), str_of(&m["body"]));
            }
        }
        Cmd::Add { title, body, after, paths } => {
            let t = c.post("/tasks", json!({ "title": title, "body": body, "after": after, "paths": paths }))?;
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
            if list(&people).is_empty() {
                println!("nobody has joined yet");
            }
            for p in list(&people) {
                let seen = dur(p["seen_ago"].as_i64().unwrap_or(0));
                let you = if p["name"] == session["name"] { " (you)" } else { "" };
                println!("{}{you}  (seen {seen} ago)  {}", str_of(&p["name"]), str_of(&p["status"]));
                if !list(&p["tasks"]).is_empty() {
                    println!("    tasks: {}", join(&p["tasks"], "#"));
                }
                if !list(&p["paths"]).is_empty() {
                    println!("    paths: {}", join(&p["paths"], ""));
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

/// Where this session keeps its seat key. One file per machine; override with PAPRO_SESSION_FILE.
fn session_path() -> PathBuf {
    std::env::var_os("PAPRO_SESSION_FILE").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".papro/session.json")
    })
}

/// `{"name", "key"}` from `papro join`, or Null if this session hasn't joined.
fn load_session() -> Value {
    fs::read_to_string(session_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

struct Client {
    url: String,
    token: String,
    key: String,
}

impl Client {
    fn request(&self, method: &str, path: &str) -> ureq::Request {
        let req = ureq::request(method, &format!("{}{path}", self.url))
            .set("Authorization", &format!("Bearer {}", self.token));
        if self.key.is_empty() { req } else { req.set("X-Papro-Session", &self.key) }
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
        let path = last.map_or_else(|| "/events/stream".to_string(), |id| format!("/events/stream?since={id}"));
        match c.request("GET", &path).call() {
            Ok(r) => {
                for line in BufReader::new(r.into_reader()).lines() {
                    let Ok(line) = line else { break };
                    let Some(e) = line.strip_prefix("data:").and_then(|d| serde_json::from_str::<Value>(d.trim()).ok())
                    else {
                        continue;
                    };
                    last = e["id"].as_i64().or(last);
                    println!("{}", fmt_event(&e));
                }
                eprintln!("stream ended; reconnecting…");
            }
            Err(ureq::Error::Status(code, _)) => return Err(format!("server refused the stream (HTTP {code})").into()),
            Err(e) => eprintln!("can't reach {}: {e}; retrying…", c.url),
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn join(v: &Value, prefix: &str) -> String {
    list(v)
        .iter()
        .map(|x| format!("{prefix}{}", x.as_str().map_or_else(|| x.to_string(), String::from)))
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
        out += &format!("  [{}]", join(&t["paths"], ""));
    }
    if !list(&t["blocked_by"]).is_empty() {
        out += &format!("  (blocked by {})", join(&t["blocked_by"], "#"));
    }
    out
}
