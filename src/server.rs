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
                                      body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS cursors   (name TEXT PRIMARY KEY, last_msg INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS tasks     (id INTEGER PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL,
                                      status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'claimed', 'done')),
                                      owner TEXT, paths TEXT NOT NULL DEFAULT '', created_by TEXT NOT NULL,
                                      created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS task_deps (task INTEGER NOT NULL, blocked_by INTEGER NOT NULL,
                                      PRIMARY KEY (task, blocked_by));
CREATE TABLE IF NOT EXISTS seats     (name TEXT PRIMARY KEY, key TEXT NOT NULL UNIQUE,
                                      status TEXT NOT NULL DEFAULT '', seen_at INTEGER NOT NULL);
";

/// Tasks, plus the ids of unfinished tasks blocking each one (column 5) and their paths (column 6).
const TASK_SQL: &str = "SELECT t.id, t.title, t.body, t.status, t.owner,
    (SELECT group_concat(d.blocked_by) FROM task_deps d JOIN tasks b ON b.id = d.blocked_by
      WHERE d.task = t.id AND b.status != 'done'),
    t.paths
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
        .route("/join", post(h_join))
        .route("/leave", post(h_leave))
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

// ---------- auth & identity ----------

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// Bearer token, or `?token=` for the browser's EventSource (which can't set headers).
async fn auth(State(s): State<AppState>, mut req: Request, next: Next) -> Result<Response, ApiError> {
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
    let key = req.headers().get("x-papro-session").and_then(|v| v.to_str().ok()).map(str::to_string);
    if let Some(key) = key {
        if let Some(name) = s.run(|c| touch(c, &key))? {
            req.extensions_mut().insert(User(name));
        }
    }
    Ok(next.run(req).await)
}

/// Constant-time compare so the token can't be guessed byte by byte.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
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
                "this session hasn't joined (or its seat was reclaimed): run `papro join <name>`",
            )
        })
    }
}

fn valid_name(n: &str) -> Result<&str, ApiError> {
    let ok = !n.is_empty() && n.len() <= 32 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(n)
    } else {
        Err(fail(StatusCode::BAD_REQUEST, format!("bad name {n:?}: use letters, digits, - or _")))
    }
}

fn new_key() -> Result<String, ApiError> {
    use std::io::Read;
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("no randomness: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Mark the seat behind `key` as seen and return its name.
fn touch(c: &Connection, key: &str) -> Result<Option<String>, ApiError> {
    let name = c
        .query_row("UPDATE seats SET seen_at = ?2 WHERE key = ?1 RETURNING name", params![key, now()], |r| r.get(0))
        .optional()?;
    Ok(name)
}

// ---------- seats: exactly two, one per pairing session ----------

#[derive(Deserialize)]
struct JoinBody {
    name: String,
}

/// Take a free seat, or reclaim your own by name (new key; the old one stops working).
fn join(c: &Connection, b: &JoinBody) -> ApiResult {
    let name = valid_name(b.name.trim())?;
    let key = new_key()?;
    let t = now();
    let rejoin = c.execute("UPDATE seats SET key = ?1, seen_at = ?2 WHERE name = ?3", params![key, t, name])? > 0;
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
        c.execute("INSERT INTO seats (name, key, seen_at) VALUES (?1, ?2, ?3)", params![name, key, t])?;
    }
    emit(c, name, "seat", if rejoin { "rejoined" } else { "joined" }.to_string())?;
    Ok(json!({ "name": name, "key": key }))
}

/// Free your seat: tasks you'd claimed reopen, which frees their paths.
fn leave(c: &Connection, u: &str) -> ApiResult {
    c.execute("DELETE FROM seats WHERE name = ?1", [u])?;
    let reopened = c.execute(
        "UPDATE tasks SET status = 'open', owner = NULL, updated_at = ?2 WHERE owner = ?1 AND status = 'claimed'",
        params![u, now()],
    )?;
    emit(c, u, "seat", format!("left ({reopened} claimed task(s) reopened)"))?;
    Ok(json!({}))
}

async fn h_join(State(s): State<AppState>, Json(b): Json<JoinBody>) -> Reply {
    s.run(|c| join(c, &b)).map(Json)
}

async fn h_leave(State(s): State<AppState>, User(u): User) -> Reply {
    s.run(|c| leave(c, &u)).map(Json)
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
    body: String,
}

/// Messages always go to your partner: with two seats there's only one other inbox.
fn send_message(c: &Connection, u: &str, b: &NewMessage) -> ApiResult {
    let body = b.body.trim();
    if body.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "message is empty"));
    }
    c.execute("INSERT INTO messages (ts, sender, body) VALUES (?1, ?2, ?3)", params![now(), u, body])?;
    let id = c.last_insert_rowid();
    emit(c, u, "message", format!("says: {body}"))?;
    Ok(json!({ "id": id }))
}

/// Your partner's messages you haven't read yet; marks them read.
fn read_inbox(c: &Connection, u: &str) -> ApiResult {
    let last: i64 = c
        .query_row("SELECT last_msg FROM cursors WHERE name = ?1", [u], |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    let mut st =
        c.prepare("SELECT id, ts, sender, body FROM messages WHERE id > ?1 AND sender != ?2 ORDER BY id")?;
    let msgs = st
        .query_map(params![last, u], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?,
                "sender": r.get::<_, String>(2)?, "body": r.get::<_, String>(3)?,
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
        "paths": r.get::<_, String>(6)?.lines().collect::<Vec<_>>(),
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
    /// Files or areas the task will edit; held while it's claimed.
    #[serde(default)]
    paths: Vec<String>,
}

fn add_task(c: &Connection, u: &str, b: &NewTask) -> ApiResult {
    let title = b.title.trim();
    if title.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "task title is empty"));
    }
    for dep in &b.after {
        get_task(c, *dep)?;
    }
    let paths = merge_paths(vec![], &b.paths)?.join("\n");
    let t = now();
    c.execute(
        "INSERT INTO tasks (title, body, paths, created_by, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![title, b.body.trim(), paths, u, t],
    )?;
    let id = c.last_insert_rowid();
    for dep in &b.after {
        c.execute("INSERT OR IGNORE INTO task_deps (task, blocked_by) VALUES (?1, ?2)", [id, *dep])?;
    }
    emit(c, u, "task", format!("added task #{id}: {title}"))?;
    get_task(c, id)
}

/// Claim task `id`, or with no id the lowest-numbered open task that isn't blocked and
/// doesn't clash with your partner's paths. `extra` paths are added to the task; claiming
/// your own task again with more paths is how you widen what it covers.
/// Runs under the global lock, so two sessions claiming at once can't both win.
fn claim(c: &Connection, u: &str, id: Option<i64>, extra: &[String]) -> ApiResult {
    let theirs = query_tasks(c, "WHERE t.status = 'claimed' AND t.owner != ?1", [u])?;
    let id = match id {
        Some(id) => id,
        None => {
            let mut free = None;
            for t in query_tasks(c, "WHERE t.status = 'open' ORDER BY t.id", [])? {
                if hash_ids(&t["blocked_by"]).is_empty() && clash(&theirs, &merge_paths(task_paths(&t), extra)?).is_none() {
                    free = t["id"].as_i64();
                    break;
                }
            }
            free.ok_or_else(|| fail(StatusCode::NOT_FOUND, "no open task that's unblocked and clear of your partner's paths"))?
        }
    };
    let t = get_task(c, id)?;
    let mine = match (str_of(&t["status"]), t["owner"].as_str()) {
        ("done", _) => return Err(fail(StatusCode::CONFLICT, format!("task #{id} is already done"))),
        ("claimed", Some(o)) if o == u => true,
        ("claimed", Some(o)) => {
            return Err(fail(StatusCode::CONFLICT, format!("task #{id} is already claimed by {o}")));
        }
        _ => false,
    };
    let blocked = hash_ids(&t["blocked_by"]);
    if !mine && !blocked.is_empty() {
        return Err(fail(StatusCode::CONFLICT, format!("task #{id} is blocked by {blocked}")));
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
        let covers = if paths.is_empty() { String::new() } else { format!(" [{}]", paths.join(", ")) };
        emit(c, u, "task", format!("claimed task #{id}: {title}{covers}"))?;
    } else if paths.len() > before.len() {
        emit(c, u, "task", format!("task #{id} now also covers {}", paths[before.len()..].join(", ")))?;
    }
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
    emit(c, u, "task", format!("gave back task #{id}: {}", str_of(&t["title"])))?;
    get_task(c, id)
}

/// Mark done (which frees its paths) and announce any tasks it was holding up.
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
    #[serde(default)]
    paths: Vec<String>,
}

async fn h_tasks(State(s): State<AppState>, Query(q): Query<TasksQuery>) -> Reply {
    s.run(|c| Ok(Value::from(query_tasks(c, "WHERE ?1 OR t.status != 'done' ORDER BY t.id", [q.all])?)))
        .map(Json)
}

async fn h_add(State(s): State<AppState>, User(u): User, Json(b): Json<NewTask>) -> Reply {
    s.run(|c| add_task(c, &u, &b)).map(Json)
}

async fn h_claim(State(s): State<AppState>, User(u): User, Json(b): Json<ClaimBody>) -> Reply {
    s.run(|c| claim(c, &u, b.id, &b.paths)).map(Json)
}

async fn h_unclaim(State(s): State<AppState>, User(u): User, Path(id): Path<i64>) -> Reply {
    s.run(|c| unclaim(c, &u, id)).map(Json)
}

async fn h_done(State(s): State<AppState>, User(u): User, Path(id): Path<i64>) -> Reply {
    s.run(|c| finish(c, &u, id)).map(Json)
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
    t["paths"].as_array().into_iter().flatten().map(|p| str_of(p).to_string()).collect()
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

// ---------- presence ----------

#[derive(Deserialize)]
struct StatusBody {
    text: String,
}

fn set_status(c: &Connection, u: &str, b: &StatusBody) -> ApiResult {
    let text = b.text.trim();
    c.execute("UPDATE seats SET status = ?1 WHERE name = ?2", params![text, u])?;
    emit(c, u, "status", format!("status: {text}"))?;
    Ok(json!({ "status": text }))
}

/// Both seats, with status, claimed tasks and the paths those tasks hold.
fn who(c: &Connection) -> ApiResult {
    let t = now();
    let tasks = query_tasks(c, "WHERE t.status = 'claimed' ORDER BY t.id", [])?;
    let mut st = c.prepare("SELECT name, status, seen_at FROM seats ORDER BY name")?;
    let people = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?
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

async fn h_status(State(s): State<AppState>, User(u): User, Json(b): Json<StatusBody>) -> Reply {
    s.run(|c| set_status(c, &u, &b)).map(Json)
}

async fn h_who(State(s): State<AppState>) -> Reply {
    s.run(who).map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(c: &Connection, title: &str, after: Vec<i64>, paths: &[&str]) -> i64 {
        let paths = paths.iter().map(|p| p.to_string()).collect();
        let b = NewTask { title: title.into(), body: String::new(), after, paths };
        add_task(c, "ryan", &b).unwrap()["id"].as_i64().unwrap()
    }

    fn seat(c: &Connection, name: &str) -> Result<String, ApiError> {
        join(c, &JoinBody { name: name.into() }).map(|v| str_of(&v["key"]).to_string())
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
        let a = task(&c, "schema", vec![], &[]);
        let b = task(&c, "migrations", vec![a], &[]);
        assert!(claim(&c, "sam", Some(b), &[]).is_err(), "blocked task can't be claimed");
        assert_eq!(claim(&c, "sam", None, &[]).unwrap()["id"], a, "next skips blocked tasks");
        assert!(claim(&c, "ryan", Some(a), &[]).is_err(), "can't take someone else's task");
        assert!(finish(&c, "ryan", a).is_err(), "can't finish someone else's task");
        finish(&c, "sam", a).unwrap();
        assert_eq!(claim(&c, "ryan", None, &[]).unwrap()["id"], b, "finishing unblocks");
        assert!(claim(&c, "sam", None, &[]).is_err(), "nothing left");
    }

    #[test]
    fn claimed_paths_conflict() {
        let c = open(":memory:").unwrap();
        let schema = task(&c, "schema", vec![], &["./src/db/"]);
        let pool = task(&c, "pool", vec![], &["src/db/pool.rs"]);
        let api = task(&c, "api", vec![], &["src/api"]);
        claim(&c, "ryan", Some(schema), &[]).unwrap();
        assert!(claim(&c, "sam", Some(pool), &[]).is_err(), "inside ryan's src/db");
        assert_eq!(claim(&c, "sam", None, &[]).unwrap()["id"], api, "next skips clashing tasks");
        assert!(claim(&c, "sam", Some(api), &["src/db/x.rs".into()]).is_err(), "can't widen into partner's paths");
        claim(&c, "ryan", Some(schema), &["src/models".into()]).unwrap(); // widen your own
        assert_eq!(task_paths(&get_task(&c, schema).unwrap()), ["src/db", "src/models"]);
        assert!(claim(&c, "sam", Some(api), &["src/models/user.rs".into()]).is_err());
        finish(&c, "ryan", schema).unwrap();
        assert!(claim(&c, "sam", Some(pool), &[]).is_ok(), "done frees paths");
    }

    #[test]
    fn two_seats_only() {
        let c = open(":memory:").unwrap();
        let ryan = seat(&c, "ryan").unwrap();
        seat(&c, "sam").unwrap();
        assert!(seat(&c, "third").is_err(), "no third seat");
        let ryan2 = seat(&c, "ryan").unwrap();
        assert_eq!(touch(&c, &ryan).unwrap(), None, "reclaiming a seat retires the old key");
        assert_eq!(touch(&c, &ryan2).unwrap().as_deref(), Some("ryan"));

        let mine = task(&c, "x", vec![], &["src"]);
        let other = task(&c, "y", vec![], &["src/lib.rs"]);
        claim(&c, "sam", Some(mine), &[]).unwrap();
        leave(&c, "sam").unwrap();
        assert_eq!(get_task(&c, mine).unwrap()["status"], "open", "leaving reopens claimed tasks");
        assert!(claim(&c, "ryan", Some(other), &[]).is_ok(), "...which frees their paths");
        assert!(seat(&c, "third").is_ok(), "seat is free again");
    }

    #[test]
    fn inbox_marks_read() {
        let c = open(":memory:").unwrap();
        send_message(&c, "ryan", &NewMessage { body: "hi".into() }).unwrap();
        send_message(&c, "ryan", &NewMessage { body: "yo".into() }).unwrap();
        assert!(send_message(&c, "ryan", &NewMessage { body: "  ".into() }).is_err());
        assert_eq!(read_inbox(&c, "sam").unwrap().as_array().unwrap().len(), 2);
        assert_eq!(read_inbox(&c, "sam").unwrap().as_array().unwrap().len(), 0);
        assert_eq!(read_inbox(&c, "ryan").unwrap().as_array().unwrap().len(), 0, "own messages skipped");
    }
}
