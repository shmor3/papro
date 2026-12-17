//! HTTP API over one SQLite file. The two seats (the pair) are global; everything else
//! (tasks, messages, statuses, events) belongs to a project. Every change writes a row
//! to `events`, which is what `papro watch` and the web page stream live.

use axum::{
    Json, Router,
    extract::{FromRequestParts, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, request::Parts},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    error::Error,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;
use tokio_stream::{Stream, StreamExt, wrappers::BroadcastStream};

/// Bump when the schema changes: an older database is refused rather than half-working.
const SCHEMA_VERSION: i64 = 4;

const SCHEMA: &str = "
CREATE TABLE events    (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, project TEXT NOT NULL,
                        actor TEXT NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL);
CREATE TABLE messages  (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, project TEXT NOT NULL,
                        sender TEXT NOT NULL, body TEXT NOT NULL);
CREATE TABLE cursors   (name TEXT NOT NULL, project TEXT NOT NULL, last_msg INTEGER NOT NULL,
                        PRIMARY KEY (name, project));
CREATE TABLE tasks     (id INTEGER PRIMARY KEY, project TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
                        status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'claimed', 'done')),
                        owner TEXT, paths TEXT NOT NULL DEFAULT '', created_by TEXT NOT NULL,
                        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE task_deps (task INTEGER NOT NULL, blocked_by INTEGER NOT NULL, PRIMARY KEY (task, blocked_by));
CREATE TABLE seats     (name TEXT PRIMARY KEY, key TEXT NOT NULL UNIQUE, seen_at INTEGER NOT NULL);
CREATE TABLE statuses  (name TEXT NOT NULL, project TEXT NOT NULL, text TEXT NOT NULL,
                        PRIMARY KEY (name, project));
CREATE TABLE settings  (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Tasks, plus the ids of unfinished tasks blocking each one (column 5) and their paths (column 6).
const TASK_SQL: &str = "SELECT t.id, t.title, t.body, t.status, t.owner,
    (SELECT group_concat(d.blocked_by) FROM task_deps d JOIN tasks b ON b.id = d.blocked_by
      WHERE d.task = t.id AND b.status != 'done'),
    t.paths
  FROM tasks t";

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

// ---------- errors ----------

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}

fn fail(code: StatusCode, msg: impl Into<String>) -> ApiError {
    ApiError(code, msg.into())
}

type ApiResult = Result<Value, ApiError>;
type Reply = Result<Json<Value>, ApiError>;

// ---------- state ----------

struct Db {
    conn: Connection,
    /// Highest event id already pushed to live watchers.
    sent: i64,
}

#[derive(Clone)]
struct AppState {
    db: Arc<Mutex<Db>>,
    feed: broadcast::Sender<Value>,
    token: Arc<str>,
}

impl AppState {
    /// Run `f` in a transaction, then push any events it wrote to live watchers.
    // ponytail: one SQLite connection behind a global mutex; plenty for two people, pool it if that ever changes
    fn run<T>(&self, f: impl FnOnce(&Connection) -> Result<T, ApiError>) -> Result<T, ApiError> {
        let mut guard = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let db = &mut *guard;
        let tx = db.conn.unchecked_transaction()?;
        let out = f(&tx)?; // early return drops `tx`, which rolls back
        tx.commit()?;
        for e in events_since(&db.conn, None, db.sent, -1)? {
            db.sent = e["id"].as_i64().unwrap_or(db.sent);
            let _ = self.feed.send(e); // Err only means nobody is watching
        }
        Ok(out)
    }
}

fn open(path: &str) -> Result<Connection, Box<dyn Error>> {
    let conn = Connection::open(path)?;
    let empty: bool = conn.query_row("SELECT count(*) = 0 FROM sqlite_master", [], |r| r.get(0))?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if empty {
        conn.execute_batch(SCHEMA)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    } else if version != SCHEMA_VERSION {
        return Err(format!(
            "{path} was made by another papro version; delete it (or pick another --db)"
        )
        .into());
    }
    Ok(conn)
}

/// The shared token: made on first start and kept in the database, so restarting the
/// server doesn't lock anyone out.
fn server_token(c: &Connection) -> Result<String, Box<dyn Error>> {
    let sql = "SELECT value FROM settings WHERE key = 'token'";
    if let Some(t) = c.query_row(sql, [], |r| r.get(0)).optional()? {
        return Ok(t);
    }
    let t = new_key().map_err(|e| e.1)?;
    c.execute(
        "INSERT INTO settings (key, value) VALUES ('token', ?1)",
        [&t],
    )?;
    Ok(t)
}

/// This laptop's LAN address: the source address the OS would use to reach another private
/// address. `connect` on a UDP socket only picks a route; nothing is sent.
fn lan_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("10.254.254.254:1").ok()?;
    s.local_addr()
        .ok()
        .map(|a| a.ip())
        .filter(|ip| !ip.is_unspecified())
}

/// The live-log link and the install/join commands, with the token. The token goes after `#`
/// in the link: browsers never send that part, so it stays out of proxy and access logs.
fn print_join(url: &str, token: &str) {
    println!("live log: {url}/#token={token}");
    println!();
    println!("each of you, inside the repo you'll pair on:");
    println!("  papro install");
    println!("  papro join --url {url} --token {token} --name <your-name>");
}

/// `papro token`: the join command for an existing database (for servers run with --hide-token).
pub fn print_token(db_path: &str, public_url: Option<&str>) -> Result<(), Box<dyn Error>> {
    if !std::path::Path::new(db_path).exists() {
        return Err(
            format!("no database at {db_path}; start `papro serve` first (or pass --db)").into(),
        );
    }
    let token = server_token(&open(db_path)?)?;
    let url = public_url.ok_or(
        "pass --public-url (or set PAPRO_PUBLIC_URL): the address people reach the server at",
    )?;
    print_join(url.trim_end_matches('/'), &token);
    Ok(())
}

pub fn serve(
    addr: &str,
    db_path: &str,
    public_url: Option<&str>,
    hide_token: bool,
) -> Result<(), Box<dyn Error>> {
    let conn = open(db_path)?;
    let token = server_token(&conn)?;
    let sent = conn.query_row("SELECT coalesce(max(id), 0) FROM events", [], |r| r.get(0))?;
    let state = AppState {
        db: Arc::new(Mutex::new(Db { conn, sent })),
        feed: broadcast::channel(1024).0,
        token: token.as_str().into(),
    };
    tokio::runtime::Runtime::new()?.block_on(async {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        let url = match public_url {
            Some(u) => u.trim_end_matches('/').to_string(),
            None => {
                let host = match bound.ip() {
                    ip if ip.is_unspecified() => lan_ip().unwrap_or(ip),
                    ip => ip,
                };
                format!("http://{host}:{}", bound.port())
            }
        };
        println!("papro serving on {bound} (data: {db_path}), reached at {url}");
        if hide_token {
            println!("token not printed (--hide-token); `papro token --db {db_path}` prints the join command");
        } else {
            print_join(&url, &token);
        }
        axum::serve(listener, router(state)).await
    })?;
    Ok(())
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/events", get(h_events))
        .route("/events/stream", get(h_stream))
        .route("/join", post(h_join))
        .route("/leave", post(h_leave))
        .route("/projects", get(h_projects))
        .route("/messages", post(h_send))
        .route("/inbox", post(h_inbox))
        .route("/tasks", get(h_tasks).post(h_add))
        .route("/tasks/claim", post(h_claim))
        .route("/tasks/{id}/unclaim", post(h_unclaim))
        .route("/tasks/{id}/done", post(h_done))
        .route("/status", post(h_status))
        .route("/who", get(h_who))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth))
        // The page holds no data; it asks for the token and passes it to the stream.
        .route("/", get(|| async { Html(include_str!("index.html")) }))
        .with_state(state)
}

// ---------- auth, identity, project ----------

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// Bearer token, or `?token=` for the browser's EventSource (which can't set headers).
async fn auth(
    State(s): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let given = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
        .or_else(|| {
            Query::<TokenQuery>::try_from_uri(req.uri())
                .ok()
                .and_then(|q| q.0.token)
        });
    if !given.is_some_and(|g| same(&g, &s.token)) {
        return Err(fail(StatusCode::UNAUTHORIZED, "bad or missing token"));
    }
    let key = req
        .headers()
        .get("x-papro-session")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(key) = key
        && let Some(name) = s.run(|c| touch(c, &key))?
    {
        req.extensions_mut().insert(User(name));
    }
    Ok(next.run(req).await)
}

/// Constant-time compare so the token can't be guessed byte by byte.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Seat and project names: letters, digits, `.`, `-` or `_`.
fn valid<'a>(what: &str, n: &'a str) -> Result<&'a str, ApiError> {
    let ok = !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if ok {
        Ok(n)
    } else {
        Err(fail(
            StatusCode::BAD_REQUEST,
            format!("bad {what} {n:?}: use letters, digits, ., - or _"),
        ))
    }
}

/// The seat name behind this request's session key (set by `auth`).
#[derive(Clone)]
struct User(String);

impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        parts.extensions.get::<User>().cloned().ok_or_else(|| {
            fail(
                StatusCode::UNAUTHORIZED,
                "this session hasn't joined (or its seat was reclaimed): run `papro join --url <url> --token <token> --name <name>`",
            )
        })
    }
}

#[derive(Deserialize)]
struct ProjectQuery {
    project: Option<String>,
}

/// The project a request is about: `X-Papro-Project`, or `?project=` for the browser.
struct Project(String);

impl<S: Send + Sync> FromRequestParts<S> for Project {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        let header = parts
            .headers
            .get("x-papro-project")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let name = header
            .or_else(|| Query::<ProjectQuery>::try_from_uri(&parts.uri).ok().and_then(|q| q.0.project))
            .ok_or_else(|| {
                fail(
                    StatusCode::BAD_REQUEST,
                    "no project: run papro inside a git repo, or pass --project / set PAPRO_PROJECT",
                )
            })?;
        Ok(Project(valid("project", &name)?.to_string()))
    }
}

fn new_key() -> Result<String, ApiError> {
    use std::io::Read;
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("no randomness: {e}"),
            )
        })?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Mark the seat behind `key` as seen and return its name.
fn touch(c: &Connection, key: &str) -> Result<Option<String>, ApiError> {
    let sql = "UPDATE seats SET seen_at = ?2 WHERE key = ?1 RETURNING name";
    Ok(c.query_row(sql, params![key, now()], |r| r.get(0))
        .optional()?)
}

// ---------- seats: exactly two, shared by all projects ----------

#[derive(Deserialize)]
struct JoinBody {
    name: String,
}

/// Take a free seat, or reclaim your own by name (new key; the old one stops working).
fn join(c: &Connection, b: &JoinBody) -> ApiResult {
    let name = valid("name", b.name.trim())?;
    let key = new_key()?;
    let t = now();
    let rejoin = c.execute(
        "UPDATE seats SET key = ?1, seen_at = ?2 WHERE name = ?3",
        params![key, t, name],
    )? > 0;
    if !rejoin {
        let taken = c
            .prepare("SELECT name FROM seats ORDER BY name")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if taken.len() >= 2 {
            return Err(fail(
                StatusCode::CONFLICT,
                format!(
                    "both seats are taken ({}); rejoin as one of those names, or one of them runs `papro leave`",
                    taken.join(" and ")
                ),
            ));
        }
        c.execute(
            "INSERT INTO seats (name, key, seen_at) VALUES (?1, ?2, ?3)",
            params![name, key, t],
        )?;
    }
    emit(
        c,
        "",
        name,
        "seat",
        if rejoin { "rejoined" } else { "joined" }.to_string(),
    )?;
    Ok(json!({ "name": name, "key": key }))
}

/// Free your seat: tasks you'd claimed in any project reopen, which frees their paths.
fn leave(c: &Connection, u: &str) -> ApiResult {
    c.execute("DELETE FROM seats WHERE name = ?1", [u])?;
    c.execute("DELETE FROM statuses WHERE name = ?1", [u])?;
    let reopened = c.execute(
        "UPDATE tasks SET status = 'open', owner = NULL, updated_at = ?2 WHERE owner = ?1 AND status = 'claimed'",
        params![u, now()],
    )?;
    emit(
        c,
        "",
        u,
        "seat",
        format!("left ({reopened} claimed task(s) reopened)"),
    )?;
    Ok(json!({}))
}

async fn h_join(State(s): State<AppState>, Json(b): Json<JoinBody>) -> Reply {
    s.run(|c| join(c, &b)).map(Json)
}

async fn h_leave(State(s): State<AppState>, User(u): User) -> Reply {
    s.run(|c| leave(c, &u)).map(Json)
}

/// Projects with any activity, most recent first.
fn projects(c: &Connection) -> ApiResult {
    let t = now();
    let mut st = c.prepare(
        "SELECT e.project, max(e.ts),
                (SELECT count(*) FROM tasks t WHERE t.project = e.project AND t.status != 'done')
           FROM events e WHERE e.project != '' GROUP BY e.project ORDER BY max(e.ts) DESC",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(json!({
                "name": r.get::<_, String>(0)?, "active_ago": t - r.get::<_, i64>(1)?,
                "open_tasks": r.get::<_, i64>(2)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Value::from(rows))
}

async fn h_projects(State(s): State<AppState>) -> Reply {
    s.run(projects).map(Json)
}

// ---------- events ----------

/// `project` "" marks seat events, which every project's log shows.
fn emit(
    c: &Connection,
    project: &str,
    actor: &str,
    kind: &str,
    text: String,
) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO events (ts, project, actor, kind, text) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![now(), project, actor, kind, text],
    )?;
    Ok(())
}

fn event_row(r: &Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?, "project": r.get::<_, String>(2)?,
        "actor": r.get::<_, String>(3)?, "kind": r.get::<_, String>(4)?, "text": r.get::<_, String>(5)?,
    }))
}

/// Events after `since`, oldest first, for one project (plus seat events) or all of them.
/// `limit` -1 means no limit.
fn events_since(
    c: &Connection,
    project: Option<&str>,
    since: i64,
    limit: i64,
) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare_cached(
        "SELECT id, ts, project, actor, kind, text FROM events
          WHERE id > ?1 AND (?2 IS NULL OR project IN (?2, '')) ORDER BY id LIMIT ?3",
    )?;
    st.query_map(params![since, project, limit], event_row)?
        .collect()
}

/// The last `n` events, oldest first, for one project (plus seat events) or all of them.
fn recent_events(c: &Connection, project: Option<&str>, n: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare_cached(
        "SELECT * FROM (SELECT id, ts, project, actor, kind, text FROM events
          WHERE ?1 IS NULL OR project IN (?1, '') ORDER BY id DESC LIMIT ?2) ORDER BY id",
    )?;
    st.query_map(params![project, n], event_row)?.collect()
}

fn in_project(e: &Value, project: Option<&str>) -> bool {
    project.is_none_or(|p| e["project"] == p || e["project"] == "")
}

#[derive(Deserialize)]
struct EventsQuery {
    since: Option<i64>,
    n: Option<i64>,
}

/// Without a project, the log covers every project.
async fn h_events(
    State(s): State<AppState>,
    project: Result<Project, ApiError>,
    Query(q): Query<EventsQuery>,
) -> Reply {
    let project = project.ok().map(|p| p.0);
    s.run(|c| {
        Ok(Value::from(match q.since {
            Some(id) => events_since(c, project.as_deref(), id, 1000)?,
            None => recent_events(c, project.as_deref(), q.n.unwrap_or(30).clamp(1, 1000))?,
        }))
    })
    .map(Json)
}

async fn h_stream(
    State(s): State<AppState>,
    headers: HeaderMap,
    project: Result<Project, ApiError>,
    Query(q): Query<EventsQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let project = project.ok().map(|p| p.0);
    // Browsers resend Last-Event-ID on reconnect, so nothing is missed or repeated.
    let since = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .or(q.since);
    // Subscribe before reading the backlog so no event falls in between.
    let live = BroadcastStream::new(s.feed.subscribe());
    let backlog = s
        .run(|c| {
            Ok(match since {
                Some(id) => events_since(c, project.as_deref(), id, -1)?,
                None => recent_events(c, project.as_deref(), 100)?,
            })
        })
        .unwrap_or_default();
    let last = backlog
        .last()
        .and_then(|e| e["id"].as_i64())
        .or(since)
        .unwrap_or(0);
    // ponytail: a watcher more than 1024 events behind skips the gap; reconnecting with ?since= fills it
    let live = live.filter_map(move |e| {
        e.ok()
            .filter(|e| e["id"].as_i64() > Some(last) && in_project(e, project.as_deref()))
    });
    let stream = tokio_stream::iter(backlog)
        .chain(live)
        .map(|e| Ok(Event::default().id(e["id"].to_string()).data(e.to_string())));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ---------- messages ----------

#[derive(Deserialize)]
struct NewMessage {
    body: String,
}

/// Messages always go to your partner: with two seats there's only one other inbox per project.
fn send_message(c: &Connection, p: &str, u: &str, b: &NewMessage) -> ApiResult {
    let body = b.body.trim();
    if body.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "message is empty"));
    }
    c.execute(
        "INSERT INTO messages (ts, project, sender, body) VALUES (?1, ?2, ?3, ?4)",
        params![now(), p, u, body],
    )?;
    let id = c.last_insert_rowid();
    emit(c, p, u, "message", format!("says: {body}"))?;
    Ok(json!({ "id": id }))
}

/// Your partner's unread messages in this project; marks them read.
fn read_inbox(c: &Connection, p: &str, u: &str) -> ApiResult {
    let last: i64 = c
        .query_row(
            "SELECT last_msg FROM cursors WHERE name = ?1 AND project = ?2",
            [u, p],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let mut st = c.prepare(
        "SELECT id, ts, sender, body FROM messages WHERE id > ?1 AND project = ?2 AND sender != ?3 ORDER BY id",
    )?;
    let msgs = st
        .query_map(params![last, p, u], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?,
                "sender": r.get::<_, String>(2)?, "body": r.get::<_, String>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if let Some(id) = msgs.last().and_then(|m| m["id"].as_i64()) {
        c.execute(
            "INSERT INTO cursors (name, project, last_msg) VALUES (?1, ?2, ?3)
             ON CONFLICT (name, project) DO UPDATE SET last_msg = ?3",
            params![u, p, id],
        )?;
    }
    Ok(Value::from(msgs))
}

async fn h_send(
    State(s): State<AppState>,
    User(u): User,
    Project(p): Project,
    Json(b): Json<NewMessage>,
) -> Reply {
    s.run(|c| send_message(c, &p, &u, &b)).map(Json)
}

async fn h_inbox(State(s): State<AppState>, User(u): User, Project(p): Project) -> Reply {
    s.run(|c| read_inbox(c, &p, &u)).map(Json)
}

// ---------- tasks ----------

fn task_row(r: &Row) -> rusqlite::Result<Value> {
    let blocked: Option<String> = r.get(5)?;
    let blocked: Vec<i64> = blocked
        .unwrap_or_default()
        .split(',')
        .filter_map(|x| x.parse().ok())
        .collect();
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "title": r.get::<_, String>(1)?, "body": r.get::<_, String>(2)?,
        "status": r.get::<_, String>(3)?, "owner": r.get::<_, Option<String>>(4)?, "blocked_by": blocked,
        "paths": r.get::<_, String>(6)?.lines().collect::<Vec<_>>(),
    }))
}

fn query_tasks(
    c: &Connection,
    filter: &str,
    p: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare(&format!("{TASK_SQL} {filter}"))?;
    st.query_map(p, task_row)?.collect()
}

/// A task in project `p`; ids from other projects are "not found", keeping projects apart.
fn get_task(c: &Connection, p: &str, id: i64) -> ApiResult {
    query_tasks(c, "WHERE t.project = ?1 AND t.id = ?2", params![p, id])?
        .pop()
        .ok_or_else(|| {
            fail(
                StatusCode::NOT_FOUND,
                format!("task #{id} not found in project {p}"),
            )
        })
}

fn unblocked(t: &Value) -> bool {
    t["blocked_by"].as_array().is_none_or(Vec::is_empty)
}

/// `[3, 4]` -> `#3, #4`
fn hash_ids(v: &Value) -> String {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|x| format!("#{x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Deserialize)]
struct NewTask {
    title: String,
    #[serde(default)]
    body: String,
    /// Tasks (in the same project) that must be done before this one can be claimed.
    #[serde(default)]
    after: Vec<i64>,
    /// Files or areas the task will edit; held while it's claimed.
    #[serde(default)]
    paths: Vec<String>,
}

fn add_task(c: &Connection, p: &str, u: &str, b: &NewTask) -> ApiResult {
    let title = b.title.trim();
    if title.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "task title is empty"));
    }
    for dep in &b.after {
        get_task(c, p, *dep)?;
    }
    let paths = merge_paths(vec![], &b.paths)?.join("\n");
    let t = now();
    c.execute(
        "INSERT INTO tasks (project, title, body, paths, created_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![p, title, b.body.trim(), paths, u, t],
    )?;
    let id = c.last_insert_rowid();
    for dep in &b.after {
        c.execute(
            "INSERT OR IGNORE INTO task_deps (task, blocked_by) VALUES (?1, ?2)",
            [id, *dep],
        )?;
    }
    emit(c, p, u, "task", format!("added task #{id}: {title}"))?;
    get_task(c, p, id)
}

/// Claim task `id`, or with no id the lowest-numbered open task that isn't blocked and
/// doesn't clash with your partner's paths. `extra` paths are added to the task; claiming
/// your own task again with more paths is how you widen what it covers.
/// Runs under the global lock, so two sessions claiming at once can't both win.
fn claim(c: &Connection, p: &str, u: &str, id: Option<i64>, extra: &[String]) -> ApiResult {
    let theirs = query_tasks(
        c,
        "WHERE t.project = ?1 AND t.status = 'claimed' AND t.owner != ?2",
        [p, u],
    )?;
    let id = match id {
        Some(id) => id,
        None => {
            let mut free = None;
            for t in query_tasks(
                c,
                "WHERE t.project = ?1 AND t.status = 'open' ORDER BY t.id",
                [p],
            )? {
                if unblocked(&t) && clash(&theirs, &merge_paths(task_paths(&t), extra)?).is_none() {
                    free = t["id"].as_i64();
                    break;
                }
            }
            free.ok_or_else(|| {
                fail(
                    StatusCode::NOT_FOUND,
                    "no open task that's unblocked and clear of your partner's paths",
                )
            })?
        }
    };
    let t = get_task(c, p, id)?;
    let mine = match (str_of(&t["status"]), t["owner"].as_str()) {
        ("done", _) => {
            return Err(fail(
                StatusCode::CONFLICT,
                format!("task #{id} is already done"),
            ));
        }
        ("claimed", Some(o)) if o == u => true,
        ("claimed", Some(o)) => {
            return Err(fail(
                StatusCode::CONFLICT,
                format!("task #{id} is already claimed by {o}"),
            ));
        }
        _ => false,
    };
    if !mine && !unblocked(&t) {
        let blocked = hash_ids(&t["blocked_by"]);
        return Err(fail(
            StatusCode::CONFLICT,
            format!("task #{id} is blocked by {blocked}"),
        ));
    }
    let before = task_paths(&t);
    let paths = merge_paths(before.clone(), extra)?;
    if let Some(why) = clash(&theirs, &paths) {
        return Err(fail(StatusCode::CONFLICT, why));
    }
    c.execute(
        "UPDATE tasks SET status = 'claimed', owner = ?1, paths = ?2, updated_at = ?3 WHERE id = ?4",
        params![u, paths.join("\n"), now(), id],
    )?;
    let title = str_of(&t["title"]);
    if !mine {
        let covers = if paths.is_empty() {
            String::new()
        } else {
            format!(" [{}]", paths.join(", "))
        };
        emit(
            c,
            p,
            u,
            "task",
            format!("claimed task #{id}: {title}{covers}"),
        )?;
    } else if paths.len() > before.len() {
        emit(
            c,
            p,
            u,
            "task",
            format!(
                "task #{id} now also covers {}",
                paths[before.len()..].join(", ")
            ),
        )?;
    }
    get_task(c, p, id)
}

fn unclaim(c: &Connection, p: &str, u: &str, id: i64) -> ApiResult {
    let t = get_task(c, p, id)?;
    if t["status"] != "claimed" || t["owner"] != u {
        return Err(fail(
            StatusCode::CONFLICT,
            format!("task #{id} isn't claimed by you"),
        ));
    }
    c.execute(
        "UPDATE tasks SET status = 'open', owner = NULL, updated_at = ?1 WHERE id = ?2",
        params![now(), id],
    )?;
    emit(
        c,
        p,
        u,
        "task",
        format!("gave back task #{id}: {}", str_of(&t["title"])),
    )?;
    get_task(c, p, id)
}

/// Mark done (which frees its paths) and announce any tasks it was holding up.
fn finish(c: &Connection, p: &str, u: &str, id: i64) -> ApiResult {
    let t = get_task(c, p, id)?;
    if t["status"] == "done" {
        return Ok(t);
    }
    if let Some(o) = t["owner"].as_str().filter(|o| *o != u) {
        return Err(fail(
            StatusCode::CONFLICT,
            format!("task #{id} is claimed by {o}"),
        ));
    }
    c.execute(
        "UPDATE tasks SET status = 'done', owner = ?1, updated_at = ?2 WHERE id = ?3",
        params![u, now(), id],
    )?;
    emit(
        c,
        p,
        u,
        "task",
        format!("finished task #{id}: {}", str_of(&t["title"])),
    )?;
    let waiting = query_tasks(
        c,
        "WHERE t.status = 'open' AND t.id IN (SELECT task FROM task_deps WHERE blocked_by = ?1) ORDER BY t.id",
        [id],
    )?;
    for w in waiting.iter().filter(|w| unblocked(w)) {
        emit(
            c,
            p,
            u,
            "task",
            format!(
                "task #{} is now unblocked: {}",
                w["id"],
                str_of(&w["title"])
            ),
        )?;
    }
    get_task(c, p, id)
}

#[derive(Deserialize)]
struct TasksQuery {
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
struct ClaimBody {
    id: Option<i64>,
    #[serde(default)]
    paths: Vec<String>,
}

async fn h_tasks(
    State(s): State<AppState>,
    Project(p): Project,
    Query(q): Query<TasksQuery>,
) -> Reply {
    let filter = "WHERE t.project = ?1 AND (?2 OR t.status != 'done') ORDER BY t.id";
    s.run(|c| Ok(Value::from(query_tasks(c, filter, params![p, q.all])?)))
        .map(Json)
}

async fn h_add(
    State(s): State<AppState>,
    User(u): User,
    Project(p): Project,
    Json(b): Json<NewTask>,
) -> Reply {
    s.run(|c| add_task(c, &p, &u, &b)).map(Json)
}

async fn h_claim(
    State(s): State<AppState>,
    User(u): User,
    Project(p): Project,
    Json(b): Json<ClaimBody>,
) -> Reply {
    s.run(|c| claim(c, &p, &u, b.id, &b.paths)).map(Json)
}

async fn h_unclaim(
    State(s): State<AppState>,
    User(u): User,
    Project(p): Project,
    Path(id): Path<i64>,
) -> Reply {
    s.run(|c| unclaim(c, &p, &u, id)).map(Json)
}

async fn h_done(
    State(s): State<AppState>,
    User(u): User,
    Project(p): Project,
    Path(id): Path<i64>,
) -> Reply {
    s.run(|c| finish(c, &p, &u, id)).map(Json)
}

// ---------- paths: what a claimed task may edit ----------

/// Repo-relative path or area name, without leading `./` or trailing `/`.
fn norm(p: &str) -> Result<String, ApiError> {
    let p = p.trim().trim_start_matches("./").trim_end_matches('/');
    if p.is_empty() || p.contains('\n') {
        Err(fail(StatusCode::BAD_REQUEST, format!("bad path {p:?}")))
    } else {
        Ok(p.to_string())
    }
}

/// `src/db` overlaps `src/db/schema.rs` (either way round), but not `src/dbx`.
fn overlaps(a: &str, b: &str) -> bool {
    let under = |x: &str, y: &str| x.strip_prefix(y).is_some_and(|rest| rest.starts_with('/'));
    a == b || under(a, b) || under(b, a)
}

fn task_paths(t: &Value) -> Vec<String> {
    t["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| str_of(p).to_string())
        .collect()
}

/// Normalised `extra` added to `base`, without duplicates.
fn merge_paths(mut base: Vec<String>, extra: &[String]) -> Result<Vec<String>, ApiError> {
    for p in extra {
        let p = norm(p)?;
        if !base.contains(&p) {
            base.push(p);
        }
    }
    Ok(base)
}

/// Why `paths` can't be claimed: the first overlap with a task in `theirs`.
fn clash(theirs: &[Value], paths: &[String]) -> Option<String> {
    theirs.iter().find_map(|t| {
        task_paths(t).into_iter().find_map(|held| {
            paths.iter().find(|p| overlaps(p, &held)).map(|p| {
                format!(
                    "{p} overlaps {held} in task #{} ({}: {})",
                    t["id"],
                    str_of(&t["owner"]),
                    str_of(&t["title"])
                )
            })
        })
    })
}

// ---------- status & who ----------

#[derive(Deserialize)]
struct StatusBody {
    text: String,
}

fn set_status(c: &Connection, p: &str, u: &str, b: &StatusBody) -> ApiResult {
    let text = b.text.trim();
    c.execute(
        "INSERT INTO statuses (name, project, text) VALUES (?1, ?2, ?3)
         ON CONFLICT (name, project) DO UPDATE SET text = ?3",
        params![u, p, text],
    )?;
    emit(c, p, u, "status", format!("status: {text}"))?;
    Ok(json!({ "status": text }))
}

/// Both seats, with their status, claimed tasks and held paths in project `p`.
fn who(c: &Connection, p: &str) -> ApiResult {
    let t = now();
    let tasks = query_tasks(
        c,
        "WHERE t.project = ?1 AND t.status = 'claimed' ORDER BY t.id",
        [p],
    )?;
    let mut st = c.prepare(
        "SELECT s.name, coalesce(st.text, ''), s.seen_at FROM seats s
           LEFT JOIN statuses st ON st.name = s.name AND st.project = ?1 ORDER BY s.name",
    )?;
    let people = st
        .query_map([p], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let out = people
        .into_iter()
        .map(|(name, status, seen)| {
            let mine: Vec<&Value> = tasks.iter().filter(|x| x["owner"] == name.as_str()).collect();
            let ids: Vec<Value> = mine.iter().map(|x| x["id"].clone()).collect();
            let paths: Vec<String> = mine.iter().flat_map(|x| task_paths(x)).collect();
            json!({ "name": name, "status": status, "seen_ago": t - seen, "tasks": ids, "paths": paths })
        })
        .collect::<Vec<_>>();
    Ok(Value::from(out))
}

async fn h_status(
    State(s): State<AppState>,
    User(u): User,
    Project(p): Project,
    Json(b): Json<StatusBody>,
) -> Reply {
    s.run(|c| set_status(c, &p, &u, &b)).map(Json)
}

async fn h_who(State(s): State<AppState>, Project(p): Project) -> Reply {
    s.run(|c| who(c, &p)).map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "papro";

    fn task_in(c: &Connection, p: &str, title: &str, after: Vec<i64>, paths: &[&str]) -> i64 {
        let paths = paths.iter().map(|p| p.to_string()).collect();
        let b = NewTask {
            title: title.into(),
            body: String::new(),
            after,
            paths,
        };
        add_task(c, p, "ryan", &b).unwrap()["id"].as_i64().unwrap()
    }

    fn task(c: &Connection, title: &str, after: Vec<i64>, paths: &[&str]) -> i64 {
        task_in(c, P, title, after, paths)
    }

    fn seat(c: &Connection, name: &str) -> Result<String, ApiError> {
        join(c, &JoinBody { name: name.into() }).map(|v| str_of(&v["key"]).to_string())
    }

    fn inbox_len(c: &Connection, p: &str, u: &str) -> usize {
        read_inbox(c, p, u).unwrap().as_array().unwrap().len()
    }

    #[test]
    fn overlap_rules() {
        assert!(overlaps("src/db", "src/db"));
        assert!(overlaps("src/db", "src/db/schema.rs"));
        assert!(overlaps("src/db/schema.rs", "src/db"));
        assert!(!overlaps("src/db", "src/dbx"));
        assert!(!overlaps("src/db/a.rs", "src/db/b.rs"));
    }

    #[test]
    fn token_is_made_once_and_kept() {
        let c = open(":memory:").unwrap();
        let t = server_token(&c).unwrap();
        assert_eq!(t.len(), 32);
        assert_eq!(server_token(&c).unwrap(), t, "restarts keep the same token");
    }

    #[test]
    fn old_databases_are_refused() {
        let file = std::env::temp_dir().join(format!("papro-test-{}.db", std::process::id()));
        let path = file.to_str().unwrap();
        Connection::open(path)
            .unwrap()
            .execute_batch("CREATE TABLE tasks (id INTEGER);")
            .unwrap();
        assert!(open(path).is_err());
        std::fs::remove_file(&file).unwrap();
        open(path).unwrap();
        assert!(open(path).is_ok(), "reopening the current version works");
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn claiming_and_blocking() {
        let c = open(":memory:").unwrap();
        let a = task(&c, "schema", vec![], &[]);
        let b = task(&c, "migrations", vec![a], &[]);
        assert!(
            claim(&c, P, "sam", Some(b), &[]).is_err(),
            "blocked task can't be claimed"
        );
        assert_eq!(
            claim(&c, P, "sam", None, &[]).unwrap()["id"],
            a,
            "next skips blocked tasks"
        );
        assert!(
            claim(&c, P, "ryan", Some(a), &[]).is_err(),
            "can't take someone else's task"
        );
        assert!(
            finish(&c, P, "ryan", a).is_err(),
            "can't finish someone else's task"
        );
        finish(&c, P, "sam", a).unwrap();
        assert_eq!(
            claim(&c, P, "ryan", None, &[]).unwrap()["id"],
            b,
            "finishing unblocks"
        );
        assert!(claim(&c, P, "sam", None, &[]).is_err(), "nothing left");
    }

    #[test]
    fn claimed_paths_conflict() {
        let c = open(":memory:").unwrap();
        let schema = task(&c, "schema", vec![], &["./src/db/"]);
        let pool = task(&c, "pool", vec![], &["src/db/pool.rs"]);
        let api = task(&c, "api", vec![], &["src/api"]);
        claim(&c, P, "ryan", Some(schema), &[]).unwrap();
        assert!(
            claim(&c, P, "sam", Some(pool), &[]).is_err(),
            "inside ryan's src/db"
        );
        assert_eq!(
            claim(&c, P, "sam", None, &[]).unwrap()["id"],
            api,
            "next skips clashing tasks"
        );
        assert!(
            claim(&c, P, "sam", Some(api), &["src/db/x.rs".into()]).is_err(),
            "can't widen into partner's paths"
        );
        claim(&c, P, "ryan", Some(schema), &["src/models".into()]).unwrap(); // widen your own
        assert_eq!(
            task_paths(&get_task(&c, P, schema).unwrap()),
            ["src/db", "src/models"]
        );
        assert!(claim(&c, P, "sam", Some(api), &["src/models/user.rs".into()]).is_err());
        finish(&c, P, "ryan", schema).unwrap();
        assert!(
            claim(&c, P, "sam", Some(pool), &[]).is_ok(),
            "done frees paths"
        );
    }

    #[test]
    fn projects_are_separate() {
        let c = open(":memory:").unwrap();
        let web = task_in(&c, "web", "landing page", vec![], &["src"]);
        let api = task_in(&c, "api", "routes", vec![], &["src"]);
        assert!(
            get_task(&c, "api", web).is_err(),
            "other project's task ids don't resolve"
        );
        assert!(claim(&c, "api", "sam", Some(web), &[]).is_err());
        assert!(
            add_task(
                &c,
                "api",
                "ryan",
                &NewTask {
                    title: "x".into(),
                    body: String::new(),
                    after: vec![web],
                    paths: vec![]
                }
            )
            .is_err(),
            "can't depend across projects"
        );
        claim(&c, "web", "ryan", Some(web), &[]).unwrap();
        assert!(
            claim(&c, "api", "sam", Some(api), &[]).is_ok(),
            "same path in another project doesn't clash"
        );

        send_message(
            &c,
            "web",
            "ryan",
            &NewMessage {
                body: "about web".into(),
            },
        )
        .unwrap();
        assert_eq!(inbox_len(&c, "api", "sam"), 0, "inboxes are per project");
        assert_eq!(inbox_len(&c, "web", "sam"), 1);

        seat(&c, "ryan").unwrap();
        set_status(
            &c,
            "web",
            "ryan",
            &StatusBody {
                text: "styling".into(),
            },
        )
        .unwrap();
        assert_eq!(
            who(&c, "api").unwrap()[0]["status"],
            "",
            "statuses are per project"
        );
        assert_eq!(who(&c, "web").unwrap()[0]["status"], "styling");
        assert!(
            recent_events(&c, Some("api"), 100)
                .unwrap()
                .iter()
                .all(|e| e["project"] != "web")
        );
        assert!(
            recent_events(&c, Some("api"), 100)
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "seat"),
            "seat events show everywhere"
        );
        assert_eq!(projects(&c).unwrap().as_array().unwrap().len(), 2);
    }

    #[test]
    fn two_seats_only() {
        let c = open(":memory:").unwrap();
        let ryan = seat(&c, "ryan").unwrap();
        seat(&c, "sam").unwrap();
        assert!(seat(&c, "third").is_err(), "no third seat");
        let ryan2 = seat(&c, "ryan").unwrap();
        assert_eq!(
            touch(&c, &ryan).unwrap(),
            None,
            "reclaiming a seat retires the old key"
        );
        assert_eq!(touch(&c, &ryan2).unwrap().as_deref(), Some("ryan"));

        let mine = task(&c, "x", vec![], &["src"]);
        let elsewhere = task_in(&c, "other", "z", vec![], &[]);
        let other = task(&c, "y", vec![], &["src/lib.rs"]);
        claim(&c, P, "sam", Some(mine), &[]).unwrap();
        claim(&c, "other", "sam", Some(elsewhere), &[]).unwrap();
        leave(&c, "sam").unwrap();
        assert_eq!(
            get_task(&c, P, mine).unwrap()["status"],
            "open",
            "leaving reopens claimed tasks"
        );
        assert_eq!(
            get_task(&c, "other", elsewhere).unwrap()["status"],
            "open",
            "...in every project"
        );
        assert!(
            claim(&c, P, "ryan", Some(other), &[]).is_ok(),
            "...which frees their paths"
        );
        assert!(seat(&c, "third").is_ok(), "seat is free again");
    }

    #[test]
    fn inbox_marks_read() {
        let c = open(":memory:").unwrap();
        send_message(&c, P, "ryan", &NewMessage { body: "hi".into() }).unwrap();
        send_message(&c, P, "ryan", &NewMessage { body: "yo".into() }).unwrap();
        assert!(send_message(&c, P, "ryan", &NewMessage { body: "  ".into() }).is_err());
        assert_eq!(inbox_len(&c, P, "sam"), 2);
        assert_eq!(inbox_len(&c, P, "sam"), 0);
        assert_eq!(inbox_len(&c, P, "ryan"), 0, "own messages skipped");
    }
}
