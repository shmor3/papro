//! HTTP API over one SQLite file. Every change writes a row to `events`,
//! which is what `papro watch` and the web page stream live.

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

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events    (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, actor TEXT NOT NULL,
                                      kind TEXT NOT NULL, text TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS messages  (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, sender TEXT NOT NULL,
                                      recipient TEXT NOT NULL, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS cursors   (name TEXT PRIMARY KEY, last_msg INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS tasks     (id INTEGER PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL,
                                      status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'claimed', 'done')),
                                      owner TEXT, created_by TEXT NOT NULL,
                                      created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS task_deps (task INTEGER NOT NULL, blocked_by INTEGER NOT NULL,
                                      PRIMARY KEY (task, blocked_by));
CREATE TABLE IF NOT EXISTS leases    (path TEXT PRIMARY KEY, owner TEXT NOT NULL, note TEXT NOT NULL,
                                      task INTEGER, ttl INTEGER NOT NULL, expires_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS presence  (name TEXT PRIMARY KEY, status TEXT NOT NULL DEFAULT '',
                                      seen_at INTEGER NOT NULL);
";

/// Tasks, plus the ids of unfinished tasks blocking each one (column 5).
const TASK_SQL: &str = "SELECT t.id, t.title, t.body, t.status, t.owner,
    (SELECT group_concat(d.blocked_by) FROM task_deps d JOIN tasks b ON b.id = d.blocked_by
      WHERE d.task = t.id AND b.status != 'done')
  FROM tasks t";

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

pub fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

// ---------- errors ----------

#[derive(Debug)]
pub struct ApiError(StatusCode, String);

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
        for e in events_since(&db.conn, db.sent, -1)? {
            db.sent = e["id"].as_i64().unwrap_or(db.sent);
            let _ = self.feed.send(e); // Err only means nobody is watching
        }
        Ok(out)
    }
}

fn open(path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

pub fn serve(addr: &str, db_path: &str, token: &str) -> Result<(), Box<dyn Error>> {
    let conn = open(db_path)?;
    let sent = conn.query_row("SELECT coalesce(max(id), 0) FROM events", [], |r| r.get(0))?;
    let state = AppState {
        db: Arc::new(Mutex::new(Db { conn, sent })),
        feed: broadcast::channel(1024).0,
        token: token.into(),
    };
    tokio::runtime::Runtime::new()?.block_on(async {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        println!(
            "papro serving on http://{} (db: {db_path}); live log in a browser at /?token=<PAPRO_TOKEN>",
            listener.local_addr()?
        );
        axum::serve(listener, router(state)).await
    })?;
    Ok(())
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/events", get(h_events))
        .route("/events/stream", get(h_stream))
        .route("/messages", post(h_send))
        .route("/inbox", post(h_inbox))
        .route("/tasks", get(h_tasks).post(h_add))
        .route("/tasks/claim", post(h_claim))
        .route("/tasks/{id}/unclaim", post(h_unclaim))
        .route("/tasks/{id}/done", post(h_done))
        .route("/locks", get(h_locks).post(h_lock))
        .route("/locks/release", post(h_unlock))
        .route("/status", post(h_status))
        .route("/who", get(h_who))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth))
        // The page holds no data; it asks for the token and passes it to the stream.
        .route("/", get(|| async { Html(include_str!("index.html")) }))
        .with_state(state)
}

// ---------- auth & identity ----------

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// Bearer token, or `?token=` for the browser's EventSource (which can't set headers).
async fn auth(State(s): State<AppState>, req: Request, next: Next) -> Result<Response, ApiError> {
    let given = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
        .or_else(|| Query::<TokenQuery>::try_from_uri(req.uri()).ok().and_then(|q| q.0.token));
    if !given.is_some_and(|g| same(&g, &s.token)) {
        return Err(fail(StatusCode::UNAUTHORIZED, "bad or missing token"));
    }
    let user = req.headers().get("x-papro-user").and_then(|v| v.to_str().ok());
    if let Some(u) = user.filter(|u| valid_name(u).is_ok()).map(str::to_string) {
        s.run(|c| touch(c, &u))?;
    }
    Ok(next.run(req).await)
}

/// Constant-time compare so the token can't be guessed byte by byte.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

struct User(String);

impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        let name = parts.headers.get("x-papro-user").and_then(|v| v.to_str().ok()).unwrap_or_default();
        Ok(User(valid_name(name)?.to_string()))
    }
}

fn valid_name(n: &str) -> Result<&str, ApiError> {
    let ok = !n.is_empty()
        && n.len() <= 32
        && n != "all"
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(n)
    } else {
        Err(fail(
            StatusCode::BAD_REQUEST,
            format!("bad user name {n:?}: set PAPRO_USER to letters, digits, - or _ (not `all`)"),
        ))
    }
}

/// Mark the user as seen. Any activity also keeps their locks alive,
/// so a laptop that goes to sleep lets its locks lapse on their own.
fn touch(c: &Connection, name: &str) -> Result<(), ApiError> {
    let t = now();
    c.execute(
        "INSERT INTO presence (name, seen_at) VALUES (?1, ?2) ON CONFLICT (name) DO UPDATE SET seen_at = ?2",
        params![name, t],
    )?;
    c.execute(
        "UPDATE leases SET expires_at = ?2 + ttl WHERE owner = ?1 AND expires_at > ?2",
        params![name, t],
    )?;
    Ok(())
}

// ---------- events ----------

fn emit(c: &Connection, actor: &str, kind: &str, text: String) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO events (ts, actor, kind, text) VALUES (?1, ?2, ?3, ?4)",
        params![now(), actor, kind, text],
    )?;
    Ok(())
}

fn event_row(r: &Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?, "actor": r.get::<_, String>(2)?,
        "kind": r.get::<_, String>(3)?, "text": r.get::<_, String>(4)?,
    }))
}

/// Events after `since`, oldest first. `limit` -1 means no limit.
fn events_since(c: &Connection, since: i64, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare_cached("SELECT id, ts, actor, kind, text FROM events WHERE id > ?1 ORDER BY id LIMIT ?2")?;
    let rows = st.query_map([since, limit], event_row)?.collect();
    rows
}

/// The last `n` events, oldest first.
fn recent_events(c: &Connection, n: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare_cached(
        "SELECT * FROM (SELECT id, ts, actor, kind, text FROM events ORDER BY id DESC LIMIT ?1) ORDER BY id",
    )?;
    let rows = st.query_map([n], event_row)?.collect();
    rows
}

#[derive(Deserialize)]
struct EventsQuery {
    since: Option<i64>,
    n: Option<i64>,
}

async fn h_events(State(s): State<AppState>, Query(q): Query<EventsQuery>) -> Reply {
    s.run(|c| {
        Ok(Value::from(match q.since {
            Some(id) => events_since(c, id, 1000)?,
            None => recent_events(c, q.n.unwrap_or(30).clamp(1, 1000))?,
        }))
    })
    .map(Json)
}

async fn h_stream(
    State(s): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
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
                Some(id) => events_since(c, id, -1)?,
                None => recent_events(c, 100)?,
            })
        })
        .unwrap_or_default();
    let last = backlog.last().and_then(|e| e["id"].as_i64()).or(since).unwrap_or(0);
    // ponytail: a watcher more than 1024 events behind skips the gap; reconnecting with ?since= fills it
    let live = live.filter_map(move |e| e.ok().filter(|e| e["id"].as_i64() > Some(last)));
    let stream = tokio_stream::iter(backlog)
        .chain(live)
        .map(|e| Ok(Event::default().id(e["id"].to_string()).data(e.to_string())));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ---------- messages ----------

#[derive(Deserialize)]
struct NewMessage {
    to: String,
    body: String,
}

fn send_message(c: &Connection, u: &str, b: &NewMessage) -> ApiResult {
    let body = b.body.trim();
    if body.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "message is empty"));
    }
    if b.to != "all" {
        let known = c.query_row("SELECT 1 FROM presence WHERE name = ?1", [&b.to], |_| Ok(())).optional()?;
        if known.is_none() {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("unknown user {:?}; people show up once they've run any papro command", b.to),
            ));
        }
    }
    c.execute(
        "INSERT INTO messages (ts, sender, recipient, body) VALUES (?1, ?2, ?3, ?4)",
        params![now(), u, b.to, body],
    )?;
    let id = c.last_insert_rowid();
    emit(c, u, "message", format!("→ {}: {body}", b.to))?;
    Ok(json!({ "id": id }))
}

/// Unread messages for `u` (direct, or broadcast by someone else); marks them read.
fn read_inbox(c: &Connection, u: &str) -> ApiResult {
    let last: i64 = c
        .query_row("SELECT last_msg FROM cursors WHERE name = ?1", [u], |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    let mut st = c.prepare(
        "SELECT id, ts, sender, recipient, body FROM messages
          WHERE id > ?1 AND (recipient = ?2 OR (recipient = 'all' AND sender != ?2)) ORDER BY id",
    )?;
    let msgs = st
        .query_map(params![last, u], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?, "sender": r.get::<_, String>(2)?,
                "recipient": r.get::<_, String>(3)?, "body": r.get::<_, String>(4)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if let Some(id) = msgs.last().and_then(|m| m["id"].as_i64()) {
        c.execute(
            "INSERT INTO cursors (name, last_msg) VALUES (?1, ?2) ON CONFLICT (name) DO UPDATE SET last_msg = ?2",
            params![u, id],
        )?;
    }
    Ok(Value::from(msgs))
}

async fn h_send(State(s): State<AppState>, User(u): User, Json(b): Json<NewMessage>) -> Reply {
    s.run(|c| send_message(c, &u, &b)).map(Json)
}

async fn h_inbox(State(s): State<AppState>, User(u): User) -> Reply {
    s.run(|c| read_inbox(c, &u)).map(Json)
}

// ---------- tasks ----------

fn task_row(r: &Row) -> rusqlite::Result<Value> {
    let blocked: Option<String> = r.get(5)?;
    let blocked: Vec<i64> = blocked.unwrap_or_default().split(',').filter_map(|x| x.parse().ok()).collect();
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "title": r.get::<_, String>(1)?, "body": r.get::<_, String>(2)?,
        "status": r.get::<_, String>(3)?, "owner": r.get::<_, Option<String>>(4)?, "blocked_by": blocked,
    }))
}

fn query_tasks(c: &Connection, filter: &str, p: impl rusqlite::Params) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare(&format!("{TASK_SQL} {filter}"))?;
    let rows = st.query_map(p, task_row)?.collect();
    rows
}

fn get_task(c: &Connection, id: i64) -> ApiResult {
    query_tasks(c, "WHERE t.id = ?1", [id])?
        .pop()
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("task #{id} not found")))
}

fn hash_ids(v: &Value) -> String {
    v.as_array().into_iter().flatten().map(|x| format!("#{x}")).collect::<Vec<_>>().join(", ")
}

#[derive(Deserialize)]
struct NewTask {
    title: String,
    #[serde(default)]
    body: String,
    /// Tasks that must be done before this one can be claimed.
    #[serde(default)]
    after: Vec<i64>,
}

fn add_task(c: &Connection, u: &str, b: &NewTask) -> ApiResult {
    let title = b.title.trim();
    if title.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "task title is empty"));
    }
    for dep in &b.after {
        get_task(c, *dep)?;
    }
    let t = now();
    c.execute(
        "INSERT INTO tasks (title, body, created_by, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![title, b.body.trim(), u, t],
    )?;
    let id = c.last_insert_rowid();
    for dep in &b.after {
        c.execute("INSERT OR IGNORE INTO task_deps (task, blocked_by) VALUES (?1, ?2)", [id, *dep])?;
    }
    emit(c, u, "task", format!("added task #{id}: {title}"))?;
    get_task(c, id)
}

/// Claim task `id`, or with no id the lowest-numbered open task that isn't blocked.
/// Runs under the global lock, so two people claiming at once can't both win.
fn claim(c: &Connection, u: &str, id: Option<i64>) -> ApiResult {
    let id = match id {
        Some(id) => id,
        None => query_tasks(c, "WHERE t.status = 'open' ORDER BY t.id", [])?
            .into_iter()
            .find(|t| hash_ids(&t["blocked_by"]).is_empty())
            .and_then(|t| t["id"].as_i64())
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no open, unblocked tasks"))?,
    };
    let t = get_task(c, id)?;
    match (str_of(&t["status"]), t["owner"].as_str()) {
        ("done", _) => return Err(fail(StatusCode::CONFLICT, format!("task #{id} is already done"))),
        ("claimed", Some(o)) if o == u => return Ok(t),
        ("claimed", Some(o)) => {
            return Err(fail(StatusCode::CONFLICT, format!("task #{id} is already claimed by {o}")));
        }
        _ => {}
    }
    let blocked = hash_ids(&t["blocked_by"]);
    if !blocked.is_empty() {
        return Err(fail(StatusCode::CONFLICT, format!("task #{id} is blocked by {blocked}")));
    }
    c.execute(
        "UPDATE tasks SET status = 'claimed', owner = ?1, updated_at = ?2 WHERE id = ?3",
        params![u, now(), id],
    )?;
    emit(c, u, "task", format!("claimed task #{id}: {}", str_of(&t["title"])))?;
    get_task(c, id)
}

fn unclaim(c: &Connection, u: &str, id: i64) -> ApiResult {
    let t = get_task(c, id)?;
    if t["status"] != "claimed" || t["owner"] != u {
        return Err(fail(StatusCode::CONFLICT, format!("task #{id} isn't claimed by you")));
    }
    c.execute(
        "UPDATE tasks SET status = 'open', owner = NULL, updated_at = ?1 WHERE id = ?2",
        params![now(), id],
    )?;
    c.execute("DELETE FROM leases WHERE task = ?1", [id])?;
    emit(c, u, "task", format!("gave back task #{id}: {}", str_of(&t["title"])))?;
    get_task(c, id)
}

/// Mark done, release the task's locks, and announce any tasks it was holding up.
fn finish(c: &Connection, u: &str, id: i64) -> ApiResult {
    let t = get_task(c, id)?;
    if t["status"] == "done" {
        return Ok(t);
    }
    if let Some(o) = t["owner"].as_str().filter(|o| *o != u) {
        return Err(fail(StatusCode::CONFLICT, format!("task #{id} is claimed by {o}")));
    }
    c.execute(
        "UPDATE tasks SET status = 'done', owner = ?1, updated_at = ?2 WHERE id = ?3",
        params![u, now(), id],
    )?;
    c.execute("DELETE FROM leases WHERE task = ?1", [id])?;
    emit(c, u, "task", format!("finished task #{id}: {}", str_of(&t["title"])))?;
    let waiting = query_tasks(
        c,
        "WHERE t.status = 'open' AND t.id IN (SELECT task FROM task_deps WHERE blocked_by = ?1) ORDER BY t.id",
        [id],
    )?;
    for w in waiting.iter().filter(|w| hash_ids(&w["blocked_by"]).is_empty()) {
        emit(c, u, "task", format!("task #{} is now unblocked: {}", w["id"], str_of(&w["title"])))?;
    }
    get_task(c, id)
}

#[derive(Deserialize)]
struct TasksQuery {
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
struct ClaimBody {
    id: Option<i64>,
}

async fn h_tasks(State(s): State<AppState>, Query(q): Query<TasksQuery>) -> Reply {
    s.run(|c| Ok(Value::from(query_tasks(c, "WHERE ?1 OR t.status != 'done' ORDER BY t.id", [q.all])?)))
        .map(Json)
}

async fn h_add(State(s): State<AppState>, User(u): User, Json(b): Json<NewTask>) -> Reply {
    s.run(|c| add_task(c, &u, &b)).map(Json)
}

async fn h_claim(State(s): State<AppState>, User(u): User, Json(b): Json<ClaimBody>) -> Reply {
    s.run(|c| claim(c, &u, b.id)).map(Json)
}

async fn h_unclaim(State(s): State<AppState>, User(u): User, Path(id): Path<i64>) -> Reply {
    s.run(|c| unclaim(c, &u, id)).map(Json)
}

async fn h_done(State(s): State<AppState>, User(u): User, Path(id): Path<i64>) -> Reply {
    s.run(|c| finish(c, &u, id)).map(Json)
}

// ---------- locks (leases that expire unless their owner stays active) ----------

/// Repo-relative path or area name, without leading `./` or trailing `/`.
fn norm(p: &str) -> Result<String, ApiError> {
    let p = p.trim().trim_start_matches("./").trim_end_matches('/');
    if p.is_empty() {
        Err(fail(StatusCode::BAD_REQUEST, "lock path is empty"))
    } else {
        Ok(p.to_string())
    }
}

/// `src/db` overlaps `src/db/schema.rs` (either way round), but not `src/dbx`.
fn overlaps(a: &str, b: &str) -> bool {
    let under = |x: &str, y: &str| x.strip_prefix(y).is_some_and(|rest| rest.starts_with('/'));
    a == b || under(a, b) || under(b, a)
}

fn leases(c: &Connection) -> rusqlite::Result<Vec<Value>> {
    let t = now();
    let mut st =
        c.prepare("SELECT path, owner, note, task, expires_at FROM leases WHERE expires_at > ?1 ORDER BY path")?;
    let rows = st
        .query_map([t], |r| {
            Ok(json!({
                "path": r.get::<_, String>(0)?, "owner": r.get::<_, String>(1)?, "note": r.get::<_, String>(2)?,
                "task": r.get::<_, Option<i64>>(3)?, "expires_in": r.get::<_, i64>(4)? - t,
            }))
        })?
        .collect();
    rows
}

#[derive(Deserialize)]
struct LockBody {
    path: String,
    #[serde(default)]
    note: String,
    ttl_min: Option<i64>,
    task: Option<i64>,
}

/// Take a lock, or renew one you hold. Fails if someone else holds an overlapping path.
fn lock(c: &Connection, u: &str, b: &LockBody) -> ApiResult {
    let path = norm(&b.path)?;
    let note = b.note.trim();
    let ttl = b.ttl_min.unwrap_or(30).clamp(1, 24 * 60) * 60;
    if let Some(id) = b.task {
        get_task(c, id)?;
    }
    let t = now();
    c.execute("DELETE FROM leases WHERE expires_at <= ?1", [t])?;
    let held = leases(c)?;
    if let Some(l) = held.iter().find(|l| l["owner"] != u && overlaps(str_of(&l["path"]), &path)) {
        let why = if str_of(&l["note"]).is_empty() { String::new() } else { format!(" ({})", str_of(&l["note"])) };
        return Err(fail(
            StatusCode::CONFLICT,
            format!("{} is locked by {}{why}", str_of(&l["path"]), str_of(&l["owner"])),
        ));
    }
    let renewing = held.iter().any(|l| l["path"] == path.as_str());
    c.execute(
        "INSERT INTO leases (path, owner, note, task, ttl, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (path) DO UPDATE SET
           note = CASE WHEN excluded.note = '' THEN note ELSE excluded.note END,
           task = coalesce(excluded.task, task), ttl = excluded.ttl, expires_at = excluded.expires_at",
        params![path, u, note, b.task, ttl, t + ttl],
    )?;
    if !renewing {
        let why = if note.is_empty() { String::new() } else { format!(" ({note})") };
        emit(c, u, "lock", format!("locked {path}{why}"))?;
    }
    Ok(json!({ "path": path, "expires_in": ttl }))
}

#[derive(Deserialize)]
struct UnlockBody {
    path: String,
    #[serde(default)]
    force: bool,
}

fn unlock(c: &Connection, u: &str, b: &UnlockBody) -> ApiResult {
    let path = norm(&b.path)?;
    let owner: String = c
        .query_row(
            "SELECT owner FROM leases WHERE path = ?1 AND expires_at > ?2",
            params![path, now()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("{path} is not locked")))?;
    if owner != u && !b.force {
        return Err(fail(
            StatusCode::CONFLICT,
            format!("{path} is locked by {owner}; use --force to remove it anyway"),
        ));
    }
    c.execute("DELETE FROM leases WHERE path = ?1", [&path])?;
    let text = if owner == u {
        format!("unlocked {path}")
    } else {
        format!("force-unlocked {path} (was held by {owner})")
    };
    emit(c, u, "lock", text)?;
    Ok(json!({ "path": path }))
}

async fn h_locks(State(s): State<AppState>) -> Reply {
    s.run(|c| Ok(Value::from(leases(c)?))).map(Json)
}

async fn h_lock(State(s): State<AppState>, User(u): User, Json(b): Json<LockBody>) -> Reply {
    s.run(|c| lock(c, &u, &b)).map(Json)
}

async fn h_unlock(State(s): State<AppState>, User(u): User, Json(b): Json<UnlockBody>) -> Reply {
    s.run(|c| unlock(c, &u, &b)).map(Json)
}

// ---------- presence ----------

#[derive(Deserialize)]
struct StatusBody {
    text: String,
}

fn set_status(c: &Connection, u: &str, b: &StatusBody) -> ApiResult {
    let text = b.text.trim();
    c.execute(
        "INSERT INTO presence (name, status, seen_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (name) DO UPDATE SET status = ?2",
        params![u, text, now()],
    )?;
    emit(c, u, "status", format!("status: {text}"))?;
    Ok(json!({ "status": text }))
}

/// Everyone seen so far, with their status, claimed tasks and locks.
fn who(c: &Connection) -> ApiResult {
    let t = now();
    let locks = leases(c)?;
    let tasks = query_tasks(c, "WHERE t.status = 'claimed' ORDER BY t.id", [])?;
    let mut st = c.prepare("SELECT name, status, seen_at FROM presence ORDER BY seen_at DESC")?;
    let people = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mine = |rows: &[Value], name: &str, key: &str| {
        rows.iter().filter(|x| x["owner"] == name).map(|x| x[key].clone()).collect::<Vec<_>>()
    };
    let out = people
        .into_iter()
        .map(|(name, status, seen)| {
            let (my_tasks, my_locks) = (mine(&tasks, &name, "id"), mine(&locks, &name, "path"));
            json!({ "name": name, "status": status, "seen_ago": t - seen, "tasks": my_tasks, "locks": my_locks })
        })
        .collect::<Vec<_>>();
    Ok(Value::from(out))
}

async fn h_status(State(s): State<AppState>, User(u): User, Json(b): Json<StatusBody>) -> Reply {
    s.run(|c| set_status(c, &u, &b)).map(Json)
}

async fn h_who(State(s): State<AppState>) -> Reply {
    s.run(who).map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(c: &Connection, title: &str, after: Vec<i64>) -> i64 {
        let b = NewTask { title: title.into(), body: String::new(), after };
        add_task(c, "ryan", &b).unwrap()["id"].as_i64().unwrap()
    }

    fn lock_as(c: &Connection, u: &str, path: &str) -> ApiResult {
        lock(c, u, &LockBody { path: path.into(), note: String::new(), ttl_min: None, task: None })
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
    fn claiming_and_blocking() {
        let c = open(":memory:").unwrap();
        let a = task(&c, "schema", vec![]);
        let b = task(&c, "migrations", vec![a]);
        assert!(claim(&c, "sam", Some(b)).is_err(), "blocked task can't be claimed");
        assert_eq!(claim(&c, "sam", None).unwrap()["id"], a, "next skips blocked tasks");
        assert!(claim(&c, "ryan", Some(a)).is_err(), "can't take someone else's task");
        assert!(finish(&c, "ryan", a).is_err(), "can't finish someone else's task");
        finish(&c, "sam", a).unwrap();
        assert_eq!(claim(&c, "ryan", None).unwrap()["id"], b, "finishing unblocks");
        assert!(claim(&c, "sam", None).is_err(), "nothing left");
    }

    #[test]
    fn locks_conflict_and_release_with_task() {
        let c = open(":memory:").unwrap();
        lock_as(&c, "ryan", "./src/db/").unwrap();
        assert!(lock_as(&c, "sam", "src/db/schema.rs").is_err(), "overlap is a conflict");
        assert!(lock_as(&c, "sam", "src").is_err(), "parent overlaps too");
        lock_as(&c, "sam", "src/api").unwrap();
        lock_as(&c, "ryan", "src/db").unwrap(); // renewing your own is fine
        assert!(unlock(&c, "sam", &UnlockBody { path: "src/db".into(), force: false }).is_err());

        let t = task(&c, "api", vec![]);
        claim(&c, "sam", Some(t)).unwrap();
        lock(&c, "sam", &LockBody { path: "src/web".into(), note: String::new(), ttl_min: None, task: Some(t) })
            .unwrap();
        finish(&c, "sam", t).unwrap();
        assert!(lock_as(&c, "ryan", "src/web").is_ok(), "done task released its lock");
    }

    #[test]
    fn inbox_marks_read() {
        let c = open(":memory:").unwrap();
        touch(&c, "sam").unwrap();
        send_message(&c, "ryan", &NewMessage { to: "sam".into(), body: "hi".into() }).unwrap();
        send_message(&c, "ryan", &NewMessage { to: "all".into(), body: "yo".into() }).unwrap();
        assert!(send_message(&c, "ryan", &NewMessage { to: "nobody".into(), body: "x".into() }).is_err());
        assert_eq!(read_inbox(&c, "sam").unwrap().as_array().unwrap().len(), 2);
        assert_eq!(read_inbox(&c, "sam").unwrap().as_array().unwrap().len(), 0);
        assert_eq!(read_inbox(&c, "ryan").unwrap().as_array().unwrap().len(), 0, "own broadcast skipped");
    }
}
