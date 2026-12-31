use crate::config::token;
use crate::{Shared, config::save, our_free_model, workbuddy};
use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    time::Instant,
};
use std::{
    fs,
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;
pub(crate) mod chat;
pub mod desktop;
pub(crate) mod message;
mod protocol;
pub mod secrets;
const WEB: i64 = 30 * 86400;
const WEB_SESSION_STORE_VERSION: u32 = 1;
const WEB_SESSION_PERSIST_INTERVAL: i64 = 3600;
const MAX_PERSISTED_WEB_SESSIONS: usize = 32;
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn key(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
fn load_web_sessions(path: &Path) -> HashMap<String, i64> {
    let Ok(payload) = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .ok_or(())
    else {
        return HashMap::new();
    };
    let current = now();
    payload["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let digest = entry["digest"].as_str().filter(|value| value.len() == 64)?;
            let expiry = entry["expires_at"].as_f64()?;
            (expiry.is_finite() && expiry > current as f64)
                .then(|| (digest.to_owned(), expiry as i64))
        })
        .collect()
}
#[derive(Default)]
struct Sessions {
    logs: HashMap<String, Arc<crate::activity::LogSession>>,
    secrets: HashMap<String, secrets::Lease>,
    secret_reads: HashMap<String, secrets::ReadLease>,
    web: HashMap<String, i64>,
    web_recorded: HashMap<String, i64>,
    web_cookie_sent: HashMap<String, i64>,
    native: HashMap<String, i64>,
    bootstrap: Option<(String, Instant)>,
    chats: HashMap<String, Vec<chat::Conversation>>,
    chat_reaping: bool,
}
const JOURNAL_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const JOURNAL_CAPACITY: usize = 128;
const REPLAY_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

struct JournalReply {
    status: StatusCode,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
}

impl JournalReply {
    fn response(&self) -> Response {
        let mut response = Response::new(Body::from(self.bytes.clone()));
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers.clone();
        response
    }
}

type JournalState = Option<Arc<JournalReply>>;

struct JournalEntry {
    id: String,
    state: tokio::sync::watch::Sender<JournalState>,
    expires_at: Option<Instant>,
}

#[derive(Default)]
struct Journal {
    entries: VecDeque<JournalEntry>,
}

struct JournalOwner {
    journal: Arc<Mutex<Journal>>,
    id: String,
    state: tokio::sync::watch::Sender<JournalState>,
}

impl JournalOwner {
    fn complete(self, reply: JournalReply) {
        let mut journal = self
            .journal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(entry) = journal
            .entries
            .iter_mut()
            .find(|entry| entry.id == self.id && entry.state.same_channel(&self.state))
        {
            entry.expires_at = Some(Instant::now() + JOURNAL_TTL);
            self.state.send_replace(Some(Arc::new(reply)));
        }
    }
}

impl Drop for JournalOwner {
    fn drop(&mut self) {
        // A pending claim drops both senders and wakes duplicate waiters.
        // Completed replies and later claims with the same id survive.
        let mut journal = self
            .journal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(index) = journal.entries.iter().position(|entry| {
            entry.expires_at.is_none()
                && entry.id == self.id
                && entry.state.same_channel(&self.state)
        }) {
            journal.entries.remove(index);
        }
    }
}

enum JournalClaim {
    Owner(JournalOwner),
    Complete(Arc<JournalReply>),
    Pending(tokio::sync::watch::Receiver<JournalState>),
    Full,
}

pub struct Admin {
    pub launch_token: String,
    sessions: Mutex<Sessions>,
    web_write: Mutex<()>,
    journal: Arc<Mutex<Journal>>,
    chat_journal: Arc<Mutex<Journal>>,
    store: PathBuf,
    core_state: PathBuf,
}
impl Admin {
    pub(crate) fn log_session(&self, session: &str) -> Arc<crate::activity::LogSession> {
        let digest = key(session);
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(logs) = sessions.logs.get(&digest) {
            return logs.clone();
        }
        let current = now();
        let Sessions {
            logs, native, web, ..
        } = &mut *sessions;
        logs.retain(|owner, _| {
            native
                .get(owner)
                .or_else(|| web.get(owner))
                .is_some_and(|expiry| *expiry > current)
        });
        logs.entry(digest).or_default().clone()
    }

    #[cfg(feature = "desktop")]
    pub fn desktop_session(&self) -> String {
        // The embedded host and this in-memory session share the process lifetime.
        let s = token();
        self.sessions
            .lock()
            .unwrap()
            .native
            .insert(key(&s), i64::MAX);
        s
    }

    pub fn open(
        root: &std::path::Path,
        metadata: Option<&Path>,
        create: bool,
    ) -> anyhow::Result<Self> {
        let store = metadata
            .and_then(Path::parent)
            .unwrap_or(root)
            .join("web-sessions.json");
        let mut sessions = Sessions::default();
        let restored = load_web_sessions(&store);
        sessions.web = restored.clone();
        sessions.web_recorded = restored;
        Ok(Self {
            launch_token: if create { token() } else { String::new() },
            sessions: Mutex::new(sessions),
            web_write: Mutex::new(()),
            journal: Default::default(),
            chat_journal: Default::default(),
            store,
            core_state: metadata
                .map(Path::to_path_buf)
                .unwrap_or_else(|| root.join("core-state.json")),
        })
    }
    pub(crate) fn core_state_path(&self) -> &Path {
        &self.core_state
    }
    pub fn bootstrap(&self, path: &Path, addr: std::net::SocketAddr) -> anyhow::Result<()> {
        anyhow::ensure!(
            addr.ip().is_loopback(),
            "private endpoint requires loopback"
        );
        let b = token();
        save(path,&json!({"kind":"loopback","address":addr.ip().to_string(),"port":addr.port(),"one_time_auth":true,"bootstrap_token":b}).to_string())?;
        self.sessions.lock().unwrap().bootstrap = Some((b, Instant::now()));
        Ok(())
    }
    pub(crate) fn auth<'a>(&self, h: &'a HeaderMap) -> Option<&'a str> {
        self.auth_session(h).map(|(session, _)| session)
    }
    fn auth_session<'a>(&self, h: &'a HeaderMap) -> Option<(&'a str, bool)> {
        let s = session_authorization(h)?;
        let k = key(s);
        let mut t = self.sessions.lock().unwrap();
        let current = now();
        if t.native.get(&k).is_some_and(|expiry| *expiry > current) {
            t.native.insert(k, current + 1800);
            return Some((s, false));
        }
        if t.web.get(&k).is_some_and(|expiry| *expiry > current) {
            let expiry = current + WEB;
            t.web.insert(k.clone(), expiry);
            let recorded = t.web_recorded.get(&k).copied().unwrap_or_default();
            let save = expiry - recorded >= WEB_SESSION_PERSIST_INTERVAL;
            if save {
                t.web_recorded.insert(k, expiry);
            }
            drop(t);
            if save {
                let _ = self.save_web_sessions();
            }
            return Some((s, true));
        }
        t.chats.remove(&k);
        let expired = t.web.remove(&k).is_some();
        let recorded = t.web_recorded.remove(&k).is_some();
        t.web_cookie_sent.remove(&k);
        drop(t);
        if expired || recorded {
            let _ = self.save_web_sessions();
        }
        None
    }
    fn web(&self, s: &str, add: bool) -> anyhow::Result<()> {
        let mut t = self.sessions.lock().unwrap();
        let current = now();
        t.web.retain(|_, v| *v > current);
        t.web_recorded.retain(|_, v| *v > current);
        let stale_cookies = t
            .web_cookie_sent
            .keys()
            .filter(|digest| !t.web.contains_key(*digest))
            .cloned()
            .collect::<Vec<_>>();
        for digest in stale_cookies {
            t.web_cookie_sent.remove(&digest);
        }
        let mut changed = add;
        if add {
            let digest = key(s);
            let expiry = current + WEB;
            t.web.insert(digest.clone(), expiry);
            t.web_recorded.insert(digest.clone(), expiry);
            t.web_cookie_sent.insert(digest, current);
        } else {
            let digest = key(s);
            t.chats.remove(&digest);
            t.web.remove(&digest);
            changed = t.web_recorded.remove(&digest).is_some();
            t.web_cookie_sent.remove(&digest);
        }
        drop(t);
        if changed {
            self.save_web_sessions()
        } else {
            Ok(())
        }
    }
    fn hello_session(&self, candidate: &str, allow_bootstrap: bool) -> Option<(String, i64, bool)> {
        let digest = key(candidate);
        let mut t = self.sessions.lock().unwrap();
        let current = now();
        let bootstrap = allow_bootstrap
            && t.bootstrap.as_ref().is_some_and(|(token, start)| {
                start.elapsed().as_secs() < 120
                    && bool::from(token.as_bytes().ct_eq(candidate.as_bytes()))
            });
        if bootstrap {
            t.bootstrap = None;
            let session = token();
            t.native.insert(key(&session), current + 1800);
            return Some((session, 1800, false));
        }
        if t.native
            .get(&digest)
            .is_some_and(|expiry| *expiry > current)
        {
            t.native.insert(digest, current + 1800);
            return Some((candidate.to_owned(), 1800, false));
        }
        if t.web.get(&digest).is_some_and(|expiry| *expiry > current) {
            let expiry = current + WEB;
            t.web.insert(digest.clone(), expiry);
            t.web_cookie_sent.insert(digest.clone(), current);
            let recorded = t.web_recorded.get(&digest).copied().unwrap_or_default();
            let save = expiry - recorded >= WEB_SESSION_PERSIST_INTERVAL;
            if save {
                t.web_recorded.insert(digest, expiry);
            }
            drop(t);
            if save {
                let _ = self.save_web_sessions();
            }
            return Some((candidate.to_owned(), WEB, true));
        }
        t.chats.remove(&digest);
        let expired = t.web.remove(&digest).is_some();
        let recorded = t.web_recorded.remove(&digest).is_some();
        t.web_cookie_sent.remove(&digest);
        drop(t);
        if expired || recorded {
            let _ = self.save_web_sessions();
        }
        None
    }
    fn save_web_sessions(&self) -> anyhow::Result<()> {
        let _write = self.web_write.lock().unwrap();
        let live = {
            let mut t = self.sessions.lock().unwrap();
            let current = now();
            t.web.retain(|_, expiry| *expiry > current);
            t.web_recorded.retain(|_, expiry| *expiry > current);
            let stale_cookies = t
                .web_cookie_sent
                .keys()
                .filter(|digest| !t.web.contains_key(*digest))
                .cloned()
                .collect::<Vec<_>>();
            for digest in stale_cookies {
                t.web_cookie_sent.remove(&digest);
            }
            let mut entries = t
                .web_recorded
                .iter()
                .map(|(digest, expiry)| (digest.clone(), *expiry))
                .collect::<Vec<_>>();
            entries.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
            entries.truncate(MAX_PERSISTED_WEB_SESSIONS);
            t.web_recorded = entries.iter().cloned().collect();
            entries
        };
        let payload = json!({
            "version": WEB_SESSION_STORE_VERSION,
            "sessions": live
                .into_iter()
                .map(|(digest, expiry)| json!({"digest":digest,"expires_at":expiry}))
                .collect::<Vec<_>>(),
        });
        save(&self.store, &serde_json::to_string(&payload)?)
    }
    fn refresh_web_cookie(&self, session: &str) -> bool {
        let digest = key(session);
        let mut t = self.sessions.lock().unwrap();
        let current = now();
        if t.web.get(&digest).is_none_or(|expiry| *expiry <= current) {
            return false;
        }
        if t.web_cookie_sent
            .get(&digest)
            .is_some_and(|sent| current - *sent < WEB_SESSION_PERSIST_INTERVAL)
        {
            return false;
        }
        t.web_cookie_sent.insert(digest, current);
        true
    }
    async fn claim_journal(&self, id: &str) -> JournalClaim {
        Self::claim_in(&self.journal, id)
    }

    fn claim_chat_journal(&self, id: &str) -> JournalClaim {
        // Core request IDs are caller-controlled. They must never address a
        // chat confirmation, even when their spelling is identical.
        Self::claim_in(&self.chat_journal, id)
    }

    fn claim_in(store: &Arc<Mutex<Journal>>, id: &str) -> JournalClaim {
        let now = Instant::now();
        let mut journal = store.lock().unwrap_or_else(|error| error.into_inner());
        journal
            .entries
            .retain(|entry| entry.expires_at.is_none_or(|expires_at| expires_at > now));
        if let Some(entry) = journal.entries.iter().find(|entry| entry.id == id) {
            return match entry.state.borrow().as_ref() {
                Some(reply) => JournalClaim::Complete(reply.clone()),
                None => JournalClaim::Pending(entry.state.subscribe()),
            };
        }
        if journal.entries.len() >= JOURNAL_CAPACITY {
            let Some(index) = journal
                .entries
                .iter()
                .position(|entry| entry.expires_at.is_some())
            else {
                return JournalClaim::Full;
            };
            journal.entries.remove(index);
        }
        let (state, _) = tokio::sync::watch::channel(None);
        journal.entries.push_back(JournalEntry {
            id: id.to_owned(),
            state: state.clone(),
            expires_at: None,
        });
        JournalClaim::Owner(JournalOwner {
            journal: store.clone(),
            id: id.to_owned(),
            state,
        })
    }
}

async fn journalled_response(
    owner: JournalOwner,
    operation: impl std::future::Future<Output = Response> + Send + 'static,
) -> Response {
    let id = owner.id.clone();
    // Dropping the HTTP waiter must not abandon a write that is still running
    // (including spawn_blocking work). This task owns both the operation and
    // its claim until the reply is recorded; an unwind drops the pending claim.
    tokio::spawn(async move {
        let (parts, body) = operation.await.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, 16 * 1024 * 1024).await else {
            return ipc_failure(&owner.id, "core_error", "Core operation failed", false);
        };
        owner.complete(JournalReply {
            status: parts.status,
            headers: parts.headers.clone(),
            bytes: bytes.clone(),
        });
        Response::from_parts(parts, Body::from(bytes))
    })
    .await
    .unwrap_or_else(|_| ipc_failure(&id, "core_error", "Core operation failed", false))
}
async fn wait_journal(
    mut state: tokio::sync::watch::Receiver<JournalState>,
) -> Option<Arc<JournalReply>> {
    let observed = async {
        loop {
            if let Some(reply) = state.borrow_and_update().as_ref() {
                return Some(reply.clone());
            }
            state.changed().await.ok()?;
        }
    };
    tokio::time::timeout(REPLAY_WAIT, observed)
        .await
        .ok()
        .flatten()
}
fn bearer(h: &HeaderMap) -> Option<&str> {
    let value = h
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?
        .trim();
    (!value.is_empty() && value.len() <= 512).then_some(value)
}
fn cookie(h: &HeaderMap) -> Option<&str> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            (name == "web-session" && !value.is_empty()).then_some(value.trim())
        })
}
fn session_authorization(h: &HeaderMap) -> Option<&str> {
    let header = bearer(h);
    let cookie = cookie(h);
    if let (Some(header), Some(cookie)) = (header, cookie)
        && (header.len() != cookie.len() || !bool::from(header.as_bytes().ct_eq(cookie.as_bytes())))
    {
        return None;
    }
    header.or(cookie)
}
pub async fn origin(
    State(app): State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path();
    let ipc = path.starts_with("/ipc");
    let ui = path == "/ui" || path.starts_with("/ui/");
    let skip_cookie_refresh = matches!(
        path,
        "/ipc/hello"
            | "/ipc/hello/"
            | "/ipc/web/login"
            | "/ipc/web/login/"
            | "/ipc/web/launch"
            | "/ipc/web/launch/"
            | "/ipc/web/logout"
            | "/ipc/web/logout/"
    );
    if !ipc && !ui {
        return next.run(req).await;
    }
    let headers = req.headers().clone();
    let browser_cookie = cookie(&headers)
        .filter(|value| session_authorization(&headers) == Some(*value))
        .map(str::to_owned);
    let mut r = next.run(req).await;
    if ipc {
        r.headers_mut().remove(header::ALLOW);
    }
    r.headers_mut().remove(header::SERVER);
    if r.status() != StatusCode::NOT_IMPLEMENTED {
        r.headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    if ipc
        && r.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"))
    {
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            "application/json; charset=utf-8".parse().unwrap(),
        );
    }
    if !skip_cookie_refresh
        && !r.headers().contains_key(header::SET_COOKIE)
        && let Some(session) = browser_cookie
        && app.admin.refresh_web_cookie(&session)
    {
        r.headers_mut().insert(
            header::SET_COOKIE,
            web_cookie(&headers, &session).parse().unwrap(),
        );
    }
    r
}
pub async fn hello(State(app): State<Shared>, h: HeaderMap, _body: axum::body::Bytes) -> Response {
    let header = bearer(&h);
    let cookie = cookie(&h);
    if let (Some(header), Some(cookie)) = (header, cookie)
        && (header.len() != cookie.len() || !bool::from(header.as_bytes().ct_eq(cookie.as_bytes())))
    {
        return ipc_unauthorized();
    }
    let Some(candidate) = header.or(cookie) else {
        return ipc_unauthorized();
    };
    let Some((session, expires, browser)) = app.admin.hello_session(candidate, header.is_some())
    else {
        return ipc_unauthorized();
    };
    let mut response = Json(json!({
        "protocol_version": 1,
        "ok": true,
        "session": {"expires_in": expires}
    }))
    .into_response();
    if browser {
        response.headers_mut().insert(
            header::SET_COOKIE,
            web_cookie(&h, &session).parse().unwrap(),
        );
    } else {
        response
            .headers_mut()
            .insert("X-LiteLLM-Core-Session", session.parse().unwrap());
    }
    response
}
pub async fn events(
    State(app): State<Shared>,
    h: HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    let Some(s) = app.admin.auth(&h) else {
        return ipc_unauthorized();
    };
    let mut subscription_id = String::new();
    let mut t = 25.0;
    for pair in raw_query.as_deref().unwrap_or_default().split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = value.replace('+', " ");
        match key {
            "subscription_id" => subscription_id = value,
            "timeout" => {
                if let Ok(value) = value.parse::<f64>() {
                    t = event_timeout(value);
                }
            }
            _ => {}
        }
    }
    let Some(event) = app.activity.poll(s, &subscription_id, t).await else {
        return ipc_error(
            StatusCode::GONE,
            "invalid",
            "subscription_gone",
            "The event subscription is gone",
            false,
        );
    };
    if app.admin.auth(&h).is_none() {
        return ipc_unauthorized();
    }
    let mut v = Value::Null;
    if let Some(event) = event {
        v = match event.kind {
            "state" | "resync"
                if event
                    .topics
                    .as_ref()
                    .is_some_and(|topics| !topics.iter().any(|topic| topic == "patch")) =>
            {
                json!({"protocol_version":1, "event":"resync", "revision":event.revision})
            }
            "job" => {
                let mut job = json!({
                    "event": "job",
                    "revision": event.revision,
                    "protocol_version": 1,
                    "job_id": event.job_id.unwrap_or_default(),
                    "state": event.state.unwrap_or_else(|| "failed".into())
                });
                if let Some(result) = event.result {
                    job["result"] = result;
                }
                job
            }
            _ => {
                let Ok(mut snapshot) = read_snapshot(app.clone(), s.to_owned(), json!({})).await
                else {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                };
                app.activity
                    .transition(
                        snapshot["snapshot"].take(),
                        event.kind == "snapshot",
                        event.kind == "resync",
                    )
                    .unwrap_or(Value::Null)
            }
        };
    }
    Json(json!({"protocol_version":1,"event":v})).into_response()
}
fn event_timeout(value: f64) -> f64 {
    if value.is_nan() || value <= 0.0 {
        0.0
    } else if value >= 25.0 {
        25.0
    } else {
        value
    }
}
fn transfer(app: Shared, h: HeaderMap, p: Value, upload: bool) -> Response {
    let Some(s) = app.admin.auth(&h) else {
        return ipc_unauthorized();
    };
    match app.core.lock().unwrap().packages.transfer(s, &p, upload) {
        Ok(v) => Json(v).into_response(),
        Err((code, message)) => ipc_error(StatusCode::BAD_REQUEST, "invalid", code, message, false),
    }
}
pub async fn file_capability(
    State(app): State<Shared>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(session) = app.admin.auth(&h) else {
        return ipc_unauthorized();
    };
    let payload = match message::decode_object(&body) {
        Ok(payload) => payload,
        Err(error) => {
            return ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                error.code,
                error.message,
                false,
            );
        }
    };
    match app
        .core
        .lock()
        .unwrap()
        .packages
        .register_path(session, &payload)
    {
        Ok(value) => Json(value).into_response(),
        Err((code, message)) => ipc_error(StatusCode::BAD_REQUEST, "invalid", code, message, false),
    }
}
pub async fn upload(State(app): State<Shared>, h: HeaderMap, body: axum::body::Bytes) -> Response {
    if app.admin.auth(&h).is_none() {
        return ipc_unauthorized();
    }
    let p = match message::decode_object(&body) {
        Ok(p) => p,
        Err(_) => {
            return ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "invalid_file_capability",
                "The selected file is unavailable",
                false,
            );
        }
    };
    transfer(app, h, p, true)
}
pub async fn download(
    State(app): State<Shared>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if app.admin.auth(&h).is_none() {
        return ipc_unauthorized();
    }
    let p = match message::decode_object(&body) {
        Ok(p) => p,
        Err(_) => {
            return ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "invalid_file_capability",
                "The export is unavailable",
                false,
            );
        }
    };
    transfer(app, h, p, false)
}
pub async fn ui(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let login = include_str!("../ui/assets/index.html");
    let page = if app.admin.auth(&headers).is_some() {
        let revision = std::env::var("YOUNG_ROUTER_WEB_CDN_COMMIT")
            .ok()
            .filter(|value| value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()))
            .unwrap_or_default();
        let startup =
            include_str!("../ui/assets/authenticated.html").replace("__YR_CDN_COMMIT__", &revision);
        Body::from(login.replace("/* authenticated */", &startup))
    } else {
        Body::from(login)
    };
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        page,
    )
        .into_response()
}
fn accepted_encodings(headers: &HeaderMap) -> String {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(",")
}

// Read only when the downstream asks for another chunk. In particular a slow
// client must not hold an entire WASM module or a blocking worker while idle.
fn asset_stream(reader: impl std::io::Read + Send + 'static) -> Body {
    Body::from_stream(futures_util::stream::try_unfold(
        reader,
        |mut reader| async move {
            tokio::task::spawn_blocking(move || -> std::io::Result<_> {
                let mut chunk = vec![0; 64 * 1024];
                let n = reader.read(&mut chunk)?;
                chunk.truncate(n);
                Ok((n != 0).then_some((chunk, reader)))
            })
            .await?
        },
    ))
}

fn open_ui_asset(path: PathBuf, mime: &'static str, gzip: bool) -> std::io::Result<Response> {
    // A raw file in a custom or development directory is authoritative, even
    // if a previous build left a compressed sibling behind.
    let (mut file, packed) = match fs::File::open(&path) {
        Ok(file) => (file, false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            (fs::File::open(path.with_added_extension("gz"))?, true)
        }
        Err(err) => return Err(err),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other("not a file"));
    }
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if packed {
        // Fetch decodes Content-Encoding before exposing chunks, so the wire
        // Content-Length is not the decoded size. Publish the gzip trailer's
        // ISIZE so the loader can still show determinate progress.
        file.seek(SeekFrom::End(-4))?;
        let mut size = [0u8; 4];
        file.read_exact(&mut size)?;
        file.seek(SeekFrom::Start(0))?;
        response = response.header(header::VARY, "Accept-Encoding").header(
            "x-uncompressed-length",
            u32::from_le_bytes(size).to_string(),
        );
        if !gzip {
            // The archive length isn't the decoded length. Let HTTP frame it.
            let body = asset_stream(flate2::read::GzDecoder::new(file));
            return Ok(response.body(body).unwrap());
        }
        response = response.header(header::CONTENT_ENCODING, "gzip");
    }
    Ok(response
        .header(header::CONTENT_LENGTH, metadata.len())
        .body(asset_stream(file))
        .unwrap())
}

async fn ui_asset(app: Shared, headers: HeaderMap, name: &str, mime: &'static str) -> Response {
    if app.admin.auth(&headers).is_none() {
        return ipc_route_not_found();
    }
    let path = app.web_assets.join(name);
    let gzip = accepts_gzip(&accepted_encodings(&headers));
    match tokio::task::spawn_blocking(move || open_ui_asset(path, mime, gzip)).await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            (StatusCode::NOT_FOUND, "Web UI assets are not built").into_response()
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot read Web UI assets",
        )
            .into_response(),
    }
}
pub async fn ui_js(State(app): State<Shared>, headers: HeaderMap) -> Response {
    ui_asset(
        app,
        headers,
        "young_router_ui.js",
        "text/javascript; charset=utf-8",
    )
    .await
}
pub async fn ui_wasm(State(app): State<Shared>, headers: HeaderMap) -> Response {
    ui_asset(app, headers, "young_router_ui_bg.wasm", "application/wasm").await
}
pub async fn ui_font(State(app): State<Shared>, headers: HeaderMap) -> Response {
    ui_asset(app, headers, "NotoSansSC.ttf", "font/ttf").await
}
pub async fn ipc_not_found() -> Response {
    ipc_route_not_found()
}
pub async fn core_head_not_supported(method: Method) -> Response {
    core_method_not_implemented(&method)
}
pub async fn core_method_fallback(method: Method) -> Response {
    if method == Method::GET || method == Method::POST {
        ipc_route_not_found()
    } else {
        core_method_not_implemented(&method)
    }
}
fn core_method_not_implemented(method: &Method) -> Response {
    let message = format!("Unsupported method ('{}')", method);
    let template = format!(
        "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: 501</p>\n        <p>Message: {message}.</p>\n        <p>Error code explanation: 501 - Server does not support this operation.</p>\n    </body>\n</html>\n"
    );
    let length = template.len();
    let body = if method == Method::HEAD {
        String::new()
    } else {
        template
    };
    Response::builder()
        .status(StatusCode::NOT_IMPLEMENTED)
        .header(header::CONNECTION, "close")
        .header(header::CONTENT_TYPE, "text/html;charset=utf-8")
        .header(header::CONTENT_LENGTH, length.to_string())
        .body(axum::body::Body::from(body))
        .expect("unsupported method response")
}
pub async fn login(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let submitted = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| {
            body.get("password")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let password = app.settings.web_password();
    if password.is_empty() || !bool::from(submitted.as_bytes().ct_eq(password.as_bytes())) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "ok": false,
                "error": {"code": "invalid_password", "message": "Web password is incorrect"}
            })),
        )
            .into_response();
    }
    browser_session(&app, &headers)
}

pub async fn launch(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let submitted = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| {
            body.get("launch")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let expected = &app.admin.launch_token;
    if expected.is_empty() || !bool::from(submitted.as_bytes().ct_eq(expected.as_bytes())) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"ok":false,"error":{"code":"invalid_launch","message":"This launch address is not valid"}}))).into_response();
    }
    browser_session(&app, &headers)
}

fn web_cookie(headers: &HeaderMap, session: &str) -> String {
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"));
    format!(
        "web-session={session}; Path=/; HttpOnly; SameSite=Strict; Max-Age={WEB}{}",
        if secure { "; Secure" } else { "" }
    )
}

fn browser_session(app: &Shared, headers: &HeaderMap) -> Response {
    let session = token();
    if app.admin.web(&session, true).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut r = (
        StatusCode::OK,
        Json(json!({"ok":true,"session":{"expires_in":WEB}})),
    )
        .into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        web_cookie(headers, &session).parse().unwrap(),
    );
    r
}
pub async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let mut tokens = Vec::new();
    if let Some(token) = bearer(&headers) {
        tokens.push(token.to_owned());
    }
    if let Some(token) = cookie(&headers)
        && !tokens.iter().any(|candidate| candidate == token)
    {
        tokens.push(token.to_owned());
    }
    // Revoke every presented session before waiting on persistence or Core.
    // Dropping a conversation also aborts its live turn and revokes queued grants.
    let mut persist = false;
    {
        let mut sessions = app.admin.sessions.lock().unwrap();
        for session in &tokens {
            let owner = key(session);
            sessions.native.remove(&owner);
            sessions.web.remove(&owner);
            persist |= sessions.web_recorded.remove(&owner).is_some();
            sessions.web_cookie_sent.remove(&owner);
            sessions.chats.remove(&owner);
            sessions.logs.remove(&owner);
            sessions.secrets.retain(|_, lease| lease.owner != owner);
            sessions
                .secret_reads
                .retain(|_, lease| lease.owner != owner);
        }
    }
    if persist {
        let _ = app.admin.save_web_sessions();
    }
    for s in &tokens {
        app.activity.remove(s);
        let mut core = app.core.lock().unwrap();
        core.discard_session(s);
        core.packages.remove(s);
    }
    close_browser_captures(&app, &tokens).await;
    let mut r = (StatusCode::OK, Json(json!({"ok":true}))).into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        "web-session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
            .parse()
            .unwrap(),
    );
    r
}
async fn close_browser_captures(app: &Shared, sessions: &[String]) {
    let closed = {
        let mut captures = app.browser_captures.lock().await;
        let ids: Vec<_> = captures
            .iter()
            .filter_map(|(id, (owner, _))| sessions.contains(owner).then_some(id.clone()))
            .collect();
        ids.into_iter()
            .filter_map(|id| captures.remove(&id).map(|(_, capture)| capture))
            .collect::<Vec<_>>()
    };
    for capture in closed {
        let mut capture = capture.lock().await;
        capture.close().await;
    }
}
pub async fn shutdown(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if app.admin.auth(&headers).is_none() {
        return ipc_unauthorized();
    }
    let trimmed = body.trim_ascii();
    if !trimmed.is_empty() && trimmed != b"{}" {
        return ipc_error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "invalid_request",
            "Host shutdown request is invalid",
            false,
        );
    }
    app.request_desktop_control(1);
    app.shutdown.notify_one();
    Json(json!({"protocol_version":1,"stopped":true})).into_response()
}
pub async fn autostart(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if app.admin.auth(&headers).is_none() {
        return ipc_unauthorized();
    }
    let payload = match message::decode_object(&body) {
        Ok(payload) => payload,
        Err(error) => {
            return ipc_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                error.code,
                error.message,
                false,
            );
        }
    };
    let enabled = payload
        .as_object()
        .filter(|object| object.len() == 1 && object.contains_key("enabled"))
        .and_then(|object| object["enabled"].as_bool());
    let Some(enabled) = enabled else {
        return ipc_error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "invalid_login_item",
            "The login item could not be updated",
            false,
        );
    };
    let available = crate::login_item::available();
    let registered = crate::login_item::set(enabled).is_ok();
    Json(json!({
        "protocol_version": 1,
        "registered": registered,
        "available": available,
    }))
    .into_response()
}
pub(crate) async fn workbuddy_runtime(app: &Shared) -> Result<&workbuddy::Runtime, String> {
    app.workbuddy_runtime_sync()
}

async fn our_free_model_runtime(app: &Shared) -> Result<&our_free_model::Runtime, String> {
    app.our_free_model_runtime_sync()
}

async fn ensure_workbuddy_ready(app: &Shared) -> Result<(), String> {
    let runtime = workbuddy_runtime(app).await?;
    if runtime.environment().is_empty() {
        return Err("The WorkBuddy integration is unavailable".into());
    }
    Ok(())
}

async fn ensure_our_free_model_ready(app: &Shared) -> Result<(), String> {
    let runtime = our_free_model_runtime(app).await?;
    runtime
        .ensure_started()
        .await
        .map_err(|_| "The Our Free Model integration is unavailable".to_owned())?;
    if runtime.environment().is_empty() {
        return Err("The Our Free Model integration is unavailable".into());
    }
    Ok(())
}

const PREPARED_PROVIDER_KEY: &str = "_young_router_prepared";

fn workbuddy_provider(kind: &str) -> Option<(&'static str, &'static str)> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "workbuddy_login" | "workbuddy" => Some((workbuddy::CN, "WorkBuddy")),
        "workbuddy_global_login" | "workbuddy-global" => {
            Some((workbuddy::GLOBAL, "WorkBuddy Global"))
        }
        _ => None,
    }
}

enum ServiceModels {
    Catalog(Option<Vec<String>>),
    Explicit(Vec<Value>),
}

fn service_models(payload: &Value) -> Result<ServiceModels, String> {
    match payload.get("models") {
        None | Some(Value::Null) => Ok(ServiceModels::Catalog(None)),
        Some(Value::Array(models)) => {
            if models.is_empty() {
                return Ok(ServiceModels::Explicit(Vec::new()));
            }
            if models.iter().all(Value::is_string) {
                let selected: Vec<String> = models
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect();
                return Ok(if selected.is_empty() {
                    ServiceModels::Explicit(Vec::new())
                } else {
                    ServiceModels::Catalog(Some(selected))
                });
            }
            if models.iter().any(Value::is_string) || models.iter().any(|model| !model.is_object())
            {
                return Err("Service provider models must be objects".into());
            }
            Ok(ServiceModels::Explicit(models.clone()))
        }
        Some(_) => Err("Service provider models must be a list".into()),
    }
}

fn remember_catalog_windows(app: &Shared, provider: &str, summary: &Value) {
    let windows = workbuddy::model_windows(&summary["models"]);
    let reasoning = workbuddy::workbuddy_model_reasoning(&summary["models"]);
    if !windows.is_empty() || !reasoning.is_empty() {
        crate::model_contexts::remember_published(
            &app.file,
            provider,
            windows.iter().map(|(name, window)| (name.clone(), *window)),
            reasoning.into_iter(),
        );
    }
    if !windows.is_empty()
        && let Ok(mut core) = app.core.lock()
    {
        core.remember_listing_windows(provider, windows);
    }
}

async fn prepare_workbuddy_service_add(
    app: &Shared,
    payload: &mut Value,
    provider: &str,
    display: &str,
) -> Result<(), String> {
    let models = service_models(payload)?;
    let prepared_models = match models {
        ServiceModels::Catalog(selected) => {
            let runtime = workbuddy_runtime(app)
                .await
                .map_err(|_| format!("The {display} model list is unavailable"))?;
            let refresh = selected.is_none();
            let document = runtime
                .operation(
                    "workbuddy_models",
                    &json!({"provider":provider,"refresh":refresh}),
                )
                .await
                .map_err(|_| format!("The {display} model list is unavailable"))?;
            workbuddy::remember_models(&app.file, provider, &document);
            crate::account_credits::record_workbuddy_models(&app.file, provider, &document);
            remember_catalog_windows(app, provider, &document);
            if document["available"] != true {
                if document["detail"] == "integration_unstaged" {
                    return Err(format!("The {display} integration is unavailable"));
                }
                return Err(format!("Sign in to {display} before adding this account"));
            }
            workbuddy::imported_models(&document, display, selected.as_deref())?
        }
        ServiceModels::Explicit(models) => {
            if let Ok(runtime) = workbuddy_runtime(app).await
                && let Ok(document) = runtime
                    .operation(
                        "workbuddy_status",
                        &json!({"provider":provider,"refresh":false}),
                    )
                    .await
            {
                let entry = &document["providers"][provider];
                if entry.is_object() {
                    workbuddy::remember_entry(&app.file, provider, entry);
                }
            }
            models
        }
    };
    let (auth_status, _) = workbuddy::projection_status(&app.file, provider);
    if let Some(payload) = payload.as_object_mut() {
        payload.insert(
            PREPARED_PROVIDER_KEY.into(),
            json!({"models":prepared_models,"auth_status":auth_status}),
        );
    }
    Ok(())
}

fn our_free_model_target(
    kind: &str,
    payload: &Value,
) -> Result<Option<(&'static str, String)>, String> {
    let kind = kind.trim().to_ascii_lowercase();
    let legacy_kilo = matches!(
        kind.as_str(),
        "our_free_model_kilo" | "our-free-model-kilo" | "kilo_login"
    );
    let supported = legacy_kilo
        || matches!(
            kind.as_str(),
            "our_free_model_login" | "our_free_model" | "our-free-model"
        );
    if !supported {
        return Ok(None);
    }
    let channel = match payload.get("channel") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.trim().to_ascii_lowercase(),
        Some(_) => return Err("The requested Our Free Model channel is unavailable".into()),
    };
    if channel.len() > 32
        || !channel
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
    {
        return Err("The requested Our Free Model channel is unavailable".into());
    }
    let channel = if legacy_kilo {
        if !channel.is_empty() && channel != "kilo" {
            return Err("The requested Our Free Model channel is unavailable".into());
        }
        "kilo".to_owned()
    } else {
        channel
    };
    let provider = our_free_model::provider_for_channel(&channel)
        .ok_or_else(|| "The requested Our Free Model channel is unavailable".to_owned())?;
    Ok(Some((provider, channel)))
}

fn stored_our_free_model_target(
    doc: &Value,
    provider_id: &str,
) -> Result<Option<(&'static str, String, Value)>, String> {
    let Some(stored_provider) = doc["providers"]
        .get(provider_id)
        .filter(|value| value.is_object())
    else {
        return Ok(None);
    };
    let kind = stored_provider["x-young-router-provider-auth"]["kind"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let legacy_kilo = matches!(
        kind.as_str(),
        "our_free_model_kilo" | "our-free-model-kilo" | "kilo_login"
    );
    if !legacy_kilo
        && !matches!(
            kind.as_str(),
            "our_free_model_login" | "our_free_model" | "our-free-model"
        )
    {
        return Ok(None);
    }
    let raw = stored_provider
        .get("channel")
        .filter(|value| !value.is_null())
        .or_else(|| stored_provider.get("x-young-router-provider-channel"))
        .or_else(|| {
            stored_provider
                .get("extra")
                .and_then(|extra| extra.get("x-young-router-provider-channel"))
        });
    let mut channel = raw
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if legacy_kilo && channel.is_empty() {
        channel = "kilo".into();
    }
    let provider = our_free_model::provider_for_channel(&channel)
        .ok_or_else(|| "The requested Our Free Model channel is unavailable".to_owned())?;
    let snapshot = stored_provider.clone();
    Ok(Some((provider, channel, snapshot)))
}

fn ofm_channel_map(document: &Value) -> BTreeMap<String, String> {
    document["channels"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, channel)| {
            let id = id.trim();
            (!id.is_empty()).then(|| {
                (
                    id.to_owned(),
                    channel.as_str().unwrap_or_default().trim().to_owned(),
                )
            })
        })
        .collect()
}

fn filtered_ofm_models(document: &Value, provider: &str) -> Vec<Value> {
    let channels = ofm_channel_map(document);
    document["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            let id = entry["id"].as_str().unwrap_or_default().trim();
            channels.get(id).map(String::as_str).map_or(
                Some(our_free_model::OPEN_CODE),
                our_free_model::provider_for_channel,
            ) == Some(provider)
        })
        .cloned()
        .collect()
}

fn ofm_lane_membership(document: &Value) -> BTreeMap<String, String> {
    let mut lanes = BTreeMap::new();
    for (route, ids) in document["routes"].as_object().into_iter().flatten() {
        let route = route.trim();
        if route.is_empty() {
            continue;
        }
        for id in ids.as_array().into_iter().flatten() {
            let id = id.as_str().unwrap_or_default().trim();
            if !id.is_empty() {
                lanes.insert(id.to_owned(), route.to_owned());
            }
        }
    }
    lanes
}

fn remember_our_free_model_catalog(app: &Shared, provider: &str, document: &Value) -> bool {
    let models = filtered_ofm_models(document, provider);
    let models = Value::Array(models);
    let windows = workbuddy::model_windows(&models);
    let reasoning = workbuddy::model_reasoning(&models);
    let lanes = ofm_lane_membership(document);
    let changed = match app.core.lock() {
        Ok(mut core) => {
            let windows_changed = core.remember_listing_windows(provider, windows.clone());
            let lanes_changed = core.remember_listing_lanes(provider, lanes);
            windows_changed || lanes_changed
        }
        Err(_) => false,
    };
    if !windows.is_empty() || !reasoning.is_empty() {
        crate::model_contexts::remember_published(
            &app.file,
            provider,
            windows.into_iter(),
            reasoning.into_iter(),
        );
    }
    changed
}

fn imported_name(value: &str, preserve_case: bool) -> String {
    let value = value.trim();
    if preserve_case {
        value.to_owned()
    } else {
        value.to_lowercase()
    }
}

fn unique_ofm_name(
    model_id: &str,
    channels: &BTreeMap<String, String>,
    taken: &BTreeSet<String>,
    preferred: &str,
    preserve_case: bool,
) -> String {
    let preferred = if preferred.trim().is_empty() {
        model_id
    } else {
        preferred
    };
    let name = imported_name(preferred, preserve_case);
    if !taken.contains(&name) {
        return name;
    }
    let channel = channels
        .get(model_id)
        .map(String::as_str)
        .unwrap_or_default()
        .trim();
    if !channel.is_empty() {
        let candidate = imported_name(&format!("{name} ({channel})"), preserve_case);
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    let mut suffix = 2usize;
    loop {
        let candidate = imported_name(&format!("{name} ({suffix})"), preserve_case);
        if !taken.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn ofm_catalog_row(document: &Value, entry: &Value, name: String) -> Value {
    let model_id = entry["id"].as_str().unwrap_or_default().trim();
    let mut row = json!({
        "name": name,
        "upstream_model": model_id,
        "enabled": true,
        "order": 0
    });
    let wire = document["wires"]
        .get(model_id)
        .and_then(Value::as_str)
        .or_else(|| entry["wire"].as_str());
    match wire {
        Some("messages") => {
            row["upstream_url_surface"] = json!("anthropic");
            row["upstream_protocol_mode"] = json!("fixed");
        }
        Some("responses") => {
            row["upstream_url_surface"] = json!("openai/responses");
            row["upstream_protocol_mode"] = json!("fixed");
        }
        Some("chat") => {
            row["upstream_url_surface"] = json!("openai/chat");
            row["upstream_protocol_mode"] = json!("fixed");
        }
        _ => {}
    }
    row
}

fn ofm_catalog_rows(
    document: &Value,
    provider: &str,
    entries: &[Value],
    taken: &mut BTreeSet<String>,
    preserve_case: bool,
) -> Result<Vec<Value>, String> {
    let channels = ofm_channel_map(document);
    let mut rows = Vec::new();
    for entry in entries {
        let model_id = entry["id"].as_str().unwrap_or_default().trim();
        if model_id.is_empty() {
            continue;
        }
        if channels.get(model_id).map(String::as_str).map_or(
            Some(our_free_model::OPEN_CODE),
            our_free_model::provider_for_channel,
        ) != Some(provider)
        {
            continue;
        }
        let preferred = entry["publicName"].as_str().unwrap_or_default();
        let name = unique_ofm_name(model_id, &channels, taken, preferred, preserve_case);
        taken.insert(name.clone());
        rows.push(ofm_catalog_row(document, entry, name));
    }
    Ok(rows)
}

async fn prepare_our_free_model_service_add(
    app: &Shared,
    payload: &mut Value,
    provider: &str,
    channel: &str,
) -> Result<(), String> {
    let prepared_models = match service_models(payload)? {
        ServiceModels::Catalog(None) => {
            let runtime = our_free_model_runtime(app)
                .await
                .map_err(|_| "The Our Free Model integration is unavailable".to_owned())?;
            let document = runtime
                .operation(
                    "our_free_model_models",
                    &json!({"provider":provider,"refresh":true}),
                )
                .await
                .map_err(|_| "The Our Free Model catalog is unavailable".to_owned())?;
            remember_our_free_model_catalog(app, provider, &document);
            if document["available"] != true {
                if document["detail"] == "integration_unstaged" {
                    return Err("The Our Free Model integration is unavailable".into());
                }
                return Err(
                    "The Our Free Model integration could not be reached from this machine".into(),
                );
            }
            let entries = filtered_ofm_models(&document, provider);
            let mut taken = BTreeSet::new();
            let rows = ofm_catalog_rows(&document, provider, &entries, &mut taken, false)?;
            if rows.is_empty() {
                return Err("The Our Free Model catalog reported no models".into());
            }
            rows
        }
        ServiceModels::Catalog(Some(_)) => {
            return Err("The selected provider publishes no catalog of its own".into());
        }
        ServiceModels::Explicit(models) => {
            ensure_our_free_model_ready(app)
                .await
                .map_err(|_| "The Our Free Model integration is unavailable".to_owned())?;
            models
        }
    };
    if let Some(payload) = payload.as_object_mut() {
        payload.insert(
            PREPARED_PROVIDER_KEY.into(),
            json!({
                "models":prepared_models,
                "auth_status":"signed_in",
                "channel":channel
            }),
        );
    }
    Ok(())
}

fn display_wire_model(value: &str) -> &str {
    match value.trim().split_once('/') {
        Some(("openai" | "anthropic" | "chatgpt", model)) => model.trim(),
        _ => value.trim(),
    }
}

fn existing_ofm_routes(doc: &Value, provider_id: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut names = BTreeSet::new();
    let mut upstreams = BTreeSet::new();
    for row in doc["model_list"].as_array().into_iter().flatten() {
        if row["model_info"]["provider"] != provider_id {
            continue;
        }
        let name = row["model_name"].as_str().unwrap_or_default().trim();
        if !name.is_empty() {
            names.insert(name.to_owned());
        }
        let upstream = row["litellm_params"]["model"].as_str().unwrap_or_default();
        let upstream = display_wire_model(upstream);
        if !upstream.is_empty() {
            upstreams.insert(upstream.to_owned());
        }
    }
    (names, upstreams)
}

fn catalog_entry_for_selector(entries: &BTreeMap<String, Value>, selector: &str) -> Option<Value> {
    if let Some(entry) = entries.get(selector) {
        return Some(entry.clone());
    }
    let matching: Vec<_> = entries
        .values()
        .filter(|entry| entry["publicName"].as_str().unwrap_or_default().trim() == selector)
        .collect();
    if matching.len() == 1 {
        return Some(matching[0].clone());
    }
    if selector.ends_with(')') {
        if let Some((label, model_id)) = selector.rsplit_once(" (")
            && let Some(entry) = entries.get(model_id.trim_end_matches(')').trim())
            && entry["publicName"].as_str().unwrap_or_default().trim() == label.trim()
        {
            return Some(entry.clone());
        }
    }
    None
}

async fn prepare_our_free_model_catalog_import(
    app: &Shared,
    payload: &mut Value,
    provider: &str,
    channel: &str,
    config_doc: &Value,
) -> Result<(), String> {
    let picked = payload["models"]
        .as_array()
        .ok_or_else(|| "Models must be a list".to_owned())?;
    let mut selections = Vec::new();
    for (index, item) in picked.iter().enumerate() {
        let selector = if let Some(value) = item.as_str() {
            value.trim().to_owned()
        } else if let Some(item) = item.as_object() {
            [
                "source_model_id",
                "upstream_model",
                "name",
                "model_name",
                "id",
                "selector",
            ]
            .into_iter()
            .find_map(|key| {
                item.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_default()
            .to_owned()
        } else {
            return Err("The service catalog no longer lists a selected model".into());
        };
        if !selector.is_empty() {
            selections.push((index, selector));
        }
    }
    let mut prepared_models = Vec::new();
    if !selections.is_empty() {
        let runtime = our_free_model_runtime(app)
            .await
            .map_err(|_| "The Our Free Model integration is unavailable".to_owned())?;
        let document = runtime
            .operation(
                "our_free_model_models",
                &json!({"provider":provider,"refresh":false}),
            )
            .await
            .map_err(|_| "The Our Free Model integration is unavailable".to_owned())?;
        remember_our_free_model_catalog(app, provider, &document);
        if document["available"] != true {
            return Err("The Our Free Model integration is unavailable".into());
        }
        let entries: BTreeMap<String, Value> = filtered_ofm_models(&document, provider)
            .into_iter()
            .filter_map(|entry| {
                let id = entry["id"].as_str().unwrap_or_default().trim().to_owned();
                (!id.is_empty()).then(|| (id, entry))
            })
            .collect();
        let (mut taken, mut existing) = existing_ofm_routes(
            config_doc,
            payload["provider_id"]
                .as_str()
                .or_else(|| payload["provider"].as_str())
                .unwrap_or_default(),
        );
        let preserve_case = payload["public_name_case"]
            .as_str()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("original"));
        let channels = ofm_channel_map(&document);
        for (index, selector) in selections {
            let entry = catalog_entry_for_selector(&entries, &selector)
                .ok_or_else(|| "The service catalog no longer lists a selected model".to_owned())?;
            let model_id = entry["id"].as_str().unwrap_or_default().trim();
            if entry_is_existing(&existing, model_id) {
                continue;
            }
            let preferred = entry["publicName"].as_str().unwrap_or_default();
            let name = unique_ofm_name(model_id, &channels, &taken, preferred, preserve_case);
            taken.insert(name.clone());
            existing.insert(model_id.to_owned());
            let mut row = ofm_catalog_row(&document, &entry, name);
            row["_young_router_prepared_index"] = json!(index);
            prepared_models.push(row);
        }
    }
    if let Some(payload) = payload.as_object_mut() {
        payload.insert(
            PREPARED_PROVIDER_KEY.into(),
            json!({
                "models":prepared_models,
                "auth_status":"signed_in",
                "channel":channel,
                "catalog_import":true
            }),
        );
    }
    Ok(())
}

fn entry_is_existing(existing: &BTreeSet<String>, model_id: &str) -> bool {
    existing.contains(model_id)
}

async fn prepare_provider_action(
    app: &Shared,
    params: &mut Value,
) -> Result<(), (&'static str, String)> {
    if params["action"]["domain"] != "providers_models" {
        return Ok(());
    }
    if let Some(payload) = params["action"]["payload"].as_object_mut() {
        payload.remove(PREPARED_PROVIDER_KEY);
    }
    let operation =
        crate::core::normalize_action_name(params["action"]["type"].as_str().unwrap_or_default());
    match operation.as_str() {
        "service_provider.add" | "service_provider_add" | "service_add_provider" => {
            let requested_kind = params["action"]["payload"]["auth_kind"]
                .as_str()
                .or_else(|| params["action"]["payload"]["kind"].as_str())
                .unwrap_or_default()
                .to_owned();
            if let Some((provider, display)) = workbuddy_provider(&requested_kind) {
                if let Some(payload) = params["action"]["payload"].as_object_mut() {
                    let mut payload_value = Value::Object(payload.clone());
                    prepare_workbuddy_service_add(app, &mut payload_value, provider, display)
                        .await
                        .map_err(|message| ("domain_error", message))?;
                    *payload = payload_value.as_object().cloned().unwrap_or_default();
                }
            } else if let Some((provider, channel)) =
                our_free_model_target(&requested_kind, &params["action"]["payload"])
                    .map_err(|message| ("domain_error", message))?
            {
                if let Some(payload) = params["action"]["payload"].as_object_mut() {
                    let mut payload_value = Value::Object(payload.clone());
                    prepare_our_free_model_service_add(app, &mut payload_value, provider, &channel)
                        .await
                        .map_err(|message| ("domain_error", message))?;
                    *payload = payload_value.as_object().cloned().unwrap_or_default();
                }
            }
        }
        "model.import_service_catalog" | "model_import_service_catalog" => {
            let provider = params["action"]["payload"]["provider_id"]
                .as_str()
                .or_else(|| params["action"]["payload"]["provider"].as_str())
                .unwrap_or_default()
                .to_owned();
            let (auth_kind, projected_doc) = {
                let core = app
                    .core
                    .lock()
                    .map_err(|_| ("core_error", "Core unavailable".to_owned()))?;
                let doc = core
                    .projected()
                    .map_err(|_| ("core_error", "Core unavailable".to_owned()))?;
                let auth_kind = doc["providers"][provider.as_str()]["x-young-router-provider-auth"]
                    ["kind"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                (auth_kind, doc)
            };
            if matches!(
                auth_kind.as_str(),
                "our_free_model_login"
                    | "our_free_model"
                    | "our-free-model"
                    | "our_free_model_kilo"
                    | "our-free-model-kilo"
                    | "kilo_login"
            ) {
                let (provider_key, channel, _provider_doc) =
                    stored_our_free_model_target(&projected_doc, &provider)
                        .map_err(|message| ("domain_error", message))?
                        .ok_or_else(|| {
                            (
                                "domain_error",
                                "The selected provider is unavailable".into(),
                            )
                        })?;
                let mut payload = params["action"]["payload"].clone();
                prepare_our_free_model_catalog_import(
                    app,
                    &mut payload,
                    provider_key,
                    &channel,
                    &projected_doc,
                )
                .await
                .map_err(|message| ("domain_error", message))?;
                params["action"]["payload"] = payload;
            } else if matches!(
                auth_kind.as_str(),
                "workbuddy_login" | "workbuddy" | "workbuddy_global_login" | "workbuddy-global"
            ) {
                ensure_workbuddy_ready(app)
                    .await
                    .map_err(|message| ("integration_unavailable", message))?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub async fn ipc(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let accept_encoding = accepted_encodings(&headers);
    let response = ipc_uncompressed(State(app), headers, body).await;
    compress_ipc_response(response, &accept_encoding).await
}

async fn ipc_uncompressed(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(session) = app.admin.auth(&headers) else {
        return ipc_unauthorized();
    };
    let req = match message::decode_object(&body) {
        Ok(req) => req,
        Err(error) => {
            return ipc_failure("invalid", error.code, error.message, false);
        }
    };
    let echo = req["request_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(256).collect::<String>())
        .unwrap_or_else(|| "invalid".into());
    if req.as_object().is_none_or(|o| {
        o.len() != 4
            || !o.contains_key("protocol_version")
            || !o.contains_key("request_id")
            || !o.contains_key("method")
            || !o.contains_key("params")
    }) {
        return ipc_failure(
            &echo,
            "invalid_request",
            "IPC request has an unsupported shape",
            false,
        );
    }
    if req["protocol_version"].as_i64() != Some(1) {
        return ipc_failure(
            &echo,
            "unsupported_version",
            "Unsupported IPC protocol version",
            false,
        );
    }
    let Some(id) = req["request_id"].as_str().filter(|value| {
        !value.is_empty() && value.len() <= 256 && !value.contains(['\0', '\r', '\n'])
    }) else {
        return ipc_failure(&echo, "invalid_request", "request_id is invalid", false);
    };
    let id = id.to_owned();
    let Some(method) = req["method"].as_str().filter(|method| {
        !method.is_empty() && method.len() <= 64 && !method.contains(['\0', '\r', '\n'])
    }) else {
        return ipc_failure(&id, "invalid_request", "method is invalid", false);
    };
    if !protocol::METHODS.contains(&method) {
        return ipc_failure(
            &id,
            "unsupported_method",
            "Unsupported Core operation",
            false,
        );
    }
    let mut prepared_params = req["params"].clone();
    if !prepared_params.is_object() {
        return ipc_failure(&id, "invalid_request", "params must be an object", false);
    }
    if let Err((code, message)) = protocol::validate(method, &prepared_params) {
        return ipc_failure(&id, code, &message, false);
    }
    // These reads need the authenticated session, but no configuration lock.
    if method == "subscribe" {
        return match app.activity.subscribe(session, &prepared_params) {
            Ok(result) => ipc_result(&id, method, result),
            Err((code, message)) => ipc_failure(&id, code, message, false),
        };
    }
    if method == "web_launch_url" {
        return match app.web_url.get() {
            Some(url) => ipc_result(&id, method, json!({"url":url})),
            None => ipc_failure(
                &id,
                "web_unavailable",
                "The browser page is not being served",
                false,
            ),
        };
    }
    // These views only read independent stores. Keep navigation responsive
    // while a configuration snapshot or provider operation owns Core.
    if method == "files" {
        let home = app.home.clone();
        let Ok(files) =
            tokio::task::spawn_blocking(move || crate::activity::visible_files(&home)).await
        else {
            return ipc_failure(&id, "core_error", "Core operation failed", true);
        };
        return ipc_result(
            &id,
            method,
            json!({
                "revision": app.core_head.load(std::sync::atomic::Ordering::Acquire),
                "files": files,
            }),
        );
    }
    if method == "logs" {
        let logs = app.admin.log_session(session);
        return match tokio::task::spawn_blocking(move || {
            if prepared_params["tab"] == "online-usage" {
                app.activity.set_online_sources(&logs, &app.file);
            }
            app.activity.view(&logs, &prepared_params)
        })
        .await
        {
            Ok(Ok(result)) => ipc_result(&id, method, result),
            Ok(Err((code, message))) => ipc_failure(&id, code, message, false),
            Err(_) => ipc_failure(&id, "core_error", "Core operation failed", true),
        };
    }
    let journal_owner = if matches!(method, "dispatch" | "apply" | "editor" | "reload") {
        match app.admin.claim_journal(&id).await {
            JournalClaim::Owner(state) => Some(state),
            JournalClaim::Complete(reply) => return reply.response(),
            JournalClaim::Pending(state) => {
                return match wait_journal(state).await {
                    Some(reply) => reply.response(),
                    None => ipc_failure(
                        &id,
                        "state_unavailable",
                        "Core is still finishing this request",
                        true,
                    ),
                };
            }
            JournalClaim::Full => {
                return ipc_failure(
                    &id,
                    "state_unavailable",
                    "Core is still finishing other requests; retry later",
                    true,
                );
            }
        }
    } else {
        None
    };
    let method = method.to_owned();
    let session = session.to_owned();
    let operation = async move {
        let method = method.as_str();
        let session = session.as_str();
        if let Err((code, message)) = prepare_provider_action(&app, &mut prepared_params).await {
            return ipc_failure(&id, code, &message, false);
        }
        let params = &prepared_params;
        if method == "dispatch"
            && params["action"]["type"]
                .as_str()
                .is_some_and(normalized_probe_action)
            && let Some(domain) = params["action"]["domain"].as_str()
        {
            let mut probe_params = match params["action"].get("payload") {
                None | Some(Value::Null) => json!({}),
                Some(Value::Object(payload)) => Value::Object(payload.clone()),
                Some(_) => {
                    return ipc_failure(
                        &id,
                        "invalid_request",
                        "Invalid operation parameters",
                        false,
                    );
                }
            };
            probe_params["domain"] = domain.into();
            let revision = match app.core.lock() {
                Ok(core) => core.rev,
                Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
            };
            let job_id = uuid::Uuid::new_v4().simple().to_string();
            app.activity
                .publish_job(revision, job_id.clone(), "running", None);
            let worker = app.clone();
            let worker_job = job_id.clone();
            let worker_domain = domain.to_owned();
            tokio::spawn(async move {
                let result = crate::probe::run(&worker, &probe_params).await;
                let revision = worker.core.lock().map(|core| core.rev).unwrap_or(revision);
                match result {
                    Ok(result) => {
                        if let Some(summary) = result["operation_summary"].as_object()
                            && let Ok(mut core) = worker.core.lock()
                        {
                            core.record_action_summary(
                                &worker_domain,
                                Value::Object(summary.clone()),
                            );
                            let current = core.rev;
                            drop(core);
                            worker.activity.publish(current, "probe");
                        }
                        let result = if result.is_object() {
                            result
                        } else {
                            json!({})
                        };
                        worker
                            .activity
                            .publish_job(revision, worker_job, "done", Some(result));
                    }
                    Err((_, message)) => {
                        let detail = safe_error_message(&message);
                        worker.activity.publish_job(
                            revision,
                            worker_job,
                            "failed",
                            Some(json!({"detail":detail})),
                        );
                    }
                }
            });
            return ipc_result(
                &id,
                "dispatch",
                json!({"revision":revision, "job_id":job_id}),
            );
        }
        if method == "dispatch"
            && params["action"]["domain"] == "providers_models"
            && let Some(raw_operation) = params["action"]["type"].as_str()
            && let operation = crate::core::normalize_action_name(raw_operation)
            && matches!(
                operation.as_str(),
                "workbuddy_status"
                    | "workbuddy_models"
                    | "workbuddy_login"
                    | "our_free_model_status"
                    | "our_free_model_models"
            )
        {
            let empty = json!({});
            let payload = if params["action"]["payload"].is_object() {
                &params["action"]["payload"]
            } else if params["action"]["payload"].is_null() {
                &empty
            } else {
                return ipc_failure(
                    &id,
                    "invalid_request",
                    "Invalid operation parameters",
                    false,
                );
            };
            if operation == "workbuddy_status"
                && payload["refresh"] != true
                && !crate::config::gateway_profile()
            {
                let provider = payload["provider"]
                    .as_str()
                    .unwrap_or(workbuddy::CN)
                    .trim()
                    .to_ascii_lowercase();
                if let Some(mut remembered) =
                    workbuddy::recent_status(&app.file, &provider, &app.settings)
                {
                    remembered["operation"] = json!(operation.as_str());
                    remembered["detail"] = json!("");
                    remembered["remembered"] = json!(true);
                    return match app.core.lock() {
                        Ok(mut core) => {
                            core.record_action_summary("providers_models", remembered.clone());
                            let current = core.rev;
                            drop(core);
                            ipc_result(
                                &id,
                                "dispatch",
                                json!({"revision":current, "action_summary":remembered}),
                            )
                        }
                        Err(_) => ipc_failure(&id, "core_error", "Core unavailable", true),
                    };
                }
            }
            let result = if operation.starts_with("workbuddy_") {
                match workbuddy_runtime(&app).await {
                    Ok(runtime) => runtime.operation(&operation, payload).await,
                    Err(message) => {
                        return ipc_failure(&id, "integration_unavailable", &message, false);
                    }
                }
            } else {
                match our_free_model_runtime(&app).await {
                    Ok(runtime) => runtime.operation(&operation, payload).await,
                    Err(message) => {
                        return ipc_failure(&id, "integration_unavailable", &message, false);
                    }
                }
            };
            return match result {
                Ok(summary) => {
                    let mut observed_changed = Vec::new();
                    let mut ofm_catalog_changed = false;
                    if operation == "workbuddy_status" {
                        observed_changed = workbuddy::remember_status(&app.file, &summary);
                        crate::account_credits::record_workbuddy_status(&app.file, &summary);
                    } else if operation == "workbuddy_models" {
                        let provider = summary["provider"].as_str().unwrap_or("workbuddy");
                        if workbuddy::remember_models(&app.file, provider, &summary) {
                            observed_changed.push(provider.to_owned());
                        }
                        crate::account_credits::record_workbuddy_models(
                            &app.file, provider, &summary,
                        );
                        remember_catalog_windows(&app, provider, &summary);
                    } else if operation == "our_free_model_models" && summary["available"] == true {
                        let provider = summary["provider"]
                            .as_str()
                            .unwrap_or(our_free_model::OPEN_CODE);
                        ofm_catalog_changed =
                            remember_our_free_model_catalog(&app, provider, &summary);
                    }
                    let (current, projected_changed) =
                        match app.core.lock() {
                            Ok(mut core) => {
                                core.record_action_summary("providers_models", summary.clone());
                                let changed_projection =
                                    ofm_catalog_changed
                                        || core.projected().ok().is_some_and(|doc| {
                                            doc["providers"].as_object().is_some_and(|providers| {
                                                providers.values().any(|provider| {
                                    let kind = provider["x-young-router-provider-auth"]["kind"]
                                        .as_str()
                                        .unwrap_or_default();
                                    observed_changed.iter().any(|observed| match kind {
                                        "workbuddy_login" => observed == workbuddy::CN,
                                        "workbuddy_global_login" => observed == workbuddy::GLOBAL,
                                        _ => false,
                                    })
                                })
                                            })
                                        });
                                let current = if changed_projection {
                                    let revision = core.advance_projection_revision();
                                    let _ = core.persist_metadata(&app);
                                    revision
                                } else {
                                    core.rev
                                };
                                (current, changed_projection)
                            }
                            Err(_) => {
                                return ipc_failure(&id, "core_error", "Core unavailable", true);
                            }
                        };
                    if projected_changed {
                        app.activity.publish(current, "managed_account.observation");
                    }
                    ipc_result(
                        &id,
                        "dispatch",
                        json!({"revision":current, "action_summary":summary}),
                    )
                }
                Err(error) => {
                    ipc_failure(&id, "integration_unavailable", &error.to_string(), false)
                }
            };
        }
        if method == "dispatch"
            && params["action"]["domain"] == "providers_models"
            && let Some(operation) = params["action"]["type"].as_str()
        {
            let normalized = operation
                .trim()
                .replace(['.', '-', '/'], "_")
                .to_ascii_lowercase();
            if matches!(
                normalized.as_str(),
                "providers_fetch_models" | "provider_fetch_models" | "fetch_models"
            ) {
                let Some(payload) = params["action"]["payload"].as_object() else {
                    return ipc_failure(
                        &id,
                        "invalid_request",
                        "Invalid operation parameters",
                        false,
                    );
                };
                let mut catalog_changed = false;
                let summary = if let Some(pending) = payload.get("pending_provider") {
                    match crate::probe::pending_provider_catalog(&app, session, pending).await {
                        Ok(summary) => summary,
                        Err((code, message)) => return ipc_failure(&id, code, message, false),
                    }
                } else {
                    let provider_id = payload
                        .get("provider_id")
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty());
                    let Some(provider_id) = provider_id else {
                        return ipc_failure(
                            &id,
                            "invalid_request",
                            "Invalid operation parameters",
                            false,
                        );
                    };
                    let key_name = payload
                        .get("api_key_name")
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty());
                    let account_ref = payload
                        .get("account_ref")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty());
                    let doc = match app.core.lock() {
                        Ok(core) => match core.probe_config() {
                            Ok(config) => config.doc,
                            Err((code, message)) => return ipc_failure(&id, code, message, false),
                        },
                        Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
                    };
                    let our_free_model_target =
                        match stored_our_free_model_target(&doc, provider_id) {
                            Ok(target) => target,
                            Err(message) => {
                                return ipc_failure(&id, "domain_error", &message, false);
                            }
                        };
                    if let Some((provider, _channel, _provider_doc)) = our_free_model_target {
                        let runtime = match our_free_model_runtime(&app).await {
                            Ok(runtime) => runtime,
                            Err(message) => {
                                return ipc_failure(
                                    &id,
                                    "integration_unavailable",
                                    &message,
                                    false,
                                );
                            }
                        };
                        match runtime
                            .operation(
                                "our_free_model_models",
                                &json!({"provider":provider,"refresh":true}),
                            )
                            .await
                        {
                            Ok(summary) => {
                                catalog_changed =
                                    remember_our_free_model_catalog(&app, provider, &summary);
                                summary
                            }
                            Err(error) => {
                                return ipc_failure(
                                    &id,
                                    "integration_unavailable",
                                    &error.to_string(),
                                    false,
                                );
                            }
                        }
                    } else {
                        let fetched = if let Some(account_ref) = account_ref {
                            crate::probe::account_catalog(&app, &doc, provider_id, account_ref)
                                .await
                        } else {
                            crate::probe::provider_catalog(&app, &doc, provider_id, key_name, &[])
                                .await
                        };
                        match fetched {
                            Ok(summary) => summary,
                            Err((code, message)) => return ipc_failure(&id, code, message, false),
                        }
                    }
                };
                let revision = match app.core.lock() {
                    Ok(mut core) => {
                        core.record_action_summary("providers_models", summary.clone());
                        if catalog_changed {
                            let revision = core.advance_projection_revision();
                            let _ = core.persist_metadata(&app);
                            revision
                        } else {
                            core.rev
                        }
                    }
                    Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
                };
                return ipc_result(
                    &id,
                    "dispatch",
                    json!({"revision":revision, "action_summary":summary}),
                );
            }
            if normalized == "provider_fetch_relay_resource_models" {
                return match crate::relay::remote::fetch_resource_models(
                    &app,
                    &params["action"]["payload"],
                )
                .await
                {
                    Ok((revision, summary)) => ipc_result(
                        &id,
                        "dispatch",
                        json!({"revision":revision, "action_summary":summary}),
                    ),
                    Err((code, message)) => ipc_failure(&id, code, message, false),
                };
            }
        }
        if method == "dispatch"
            && params["action"]["domain"] == "relay_accounts"
            && let Some(operation) = params["action"]["type"].as_str()
        {
            if params["apply"] == true {
                let _guard = app.relay_edits.lock().await;
                return match crate::relay::remote::save_account_key(&app, &headers, params).await {
                    Ok(result) => ipc_result(&id, "dispatch", result),
                    Err((code, message)) => ipc_failure(&id, code, message, false),
                };
            }
            let normalized = operation
                .trim()
                .replace(['.', '-', '/'], "_")
                .to_ascii_lowercase();
            let refresh = matches!(
                normalized.as_str(),
                "resources_refresh" | "relay_resources_refresh" | "account_resources_refresh"
            );
            let import = matches!(
                normalized.as_str(),
                "resources_import" | "relay_resources_import" | "account_resources_import"
            );
            let detect = matches!(
                normalized.as_str(),
                "detect_type" | "account_detect_type" | "relay_detect_type"
            );
            let catalog = normalized == "resource_catalog";
            let session_retry = normalized == "session_retry";
            let empty = json!({});
            if session_retry {
                return match crate::relay::remote::login::session_retry(
                    &app,
                    session,
                    &params["action"]["payload"],
                )
                .await
                {
                    Ok(result) => ipc_result(&id, "dispatch", result),
                    Err((code, message)) => ipc_failure(&id, code, message, false),
                };
            }
            if catalog {
                let payload = if params["action"]["payload"].is_object() {
                    &params["action"]["payload"]
                } else if params["action"]["payload"].is_null() {
                    &empty
                } else {
                    return ipc_failure(&id, "invalid_payload", "payload must be an object", false);
                };
                return match crate::relay::remote::selected_key_catalog(&app, payload).await {
                    Ok((revision, summary)) => ipc_result(
                        &id,
                        "dispatch",
                        json!({"revision":revision,"action_summary":summary}),
                    ),
                    Err((code, message)) => ipc_failure(&id, code, message, false),
                };
            }
            if detect {
                let _guard = app.relay_edits.lock().await;
                let current = match app.core.lock() {
                    Ok(core)
                        if params
                            .get("revision")
                            .is_none_or(|revision| core.revision_is_current(revision)) =>
                    {
                        core.rev
                    }
                    Ok(_) => {
                        return ipc_failure(
                            &id,
                            "revision_conflict",
                            "Configuration changed; reload before editing",
                            false,
                        );
                    }
                    Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
                };
                let payload = if params["action"]["payload"].is_object() {
                    &params["action"]["payload"]
                } else if params["action"]["payload"].is_null() {
                    &empty
                } else {
                    return ipc_failure(
                        &id,
                        "invalid_request",
                        "Invalid operation parameters",
                        false,
                    );
                };
                let summary = match crate::relay::remote::detect_type(&app, payload).await {
                    Ok(summary) => summary,
                    Err((code, message)) => return ipc_failure(&id, code, message, false),
                };
                if let Ok(mut core) = app.core.lock() {
                    core.record_action_entry("relay_accounts", summary.clone());
                }
                return ipc_result(
                    &id,
                    "dispatch",
                    json!({"revision":current, "action_summary":summary}),
                );
            }
            if refresh || import {
                let payload = if params["action"]["payload"].is_object() {
                    &params["action"]["payload"]
                } else if params["action"]["payload"].is_null() {
                    &empty
                } else {
                    return ipc_failure(
                        &id,
                        "invalid_request",
                        "Invalid operation parameters",
                        false,
                    );
                };
                let account_id = payload
                    .get("account_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                let Some(account_id) = account_id else {
                    return ipc_failure(&id, "invalid_action", "Invalid station or account", false);
                };
                let _guard = app.relay_edits.lock().await;
                let current = match app.core.lock() {
                    Ok(core)
                        if params
                            .get("revision")
                            .is_none_or(|revision| core.revision_is_current(revision)) =>
                    {
                        core.rev
                    }
                    Ok(_) => {
                        return ipc_failure(
                            &id,
                            "revision_conflict",
                            "Configuration changed; reload before editing",
                            false,
                        );
                    }
                    Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
                };
                if refresh {
                    let force = payload
                        .get("force")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let body = json!({
                        "account_id": account_id,
                        "revision": current,
                        "force": force,
                    });
                    let result =
                        match crate::relay::remote::dispatch_refresh(&app, &headers, &body).await {
                            Ok(result) => result,
                            Err((code, message)) => return ipc_failure(&id, code, message, false),
                        };
                    let summary = json!({
                        "account_id": result["account_id"].as_str().unwrap_or(account_id),
                        "resource_status": result["resource_status"].as_str().unwrap_or("unavailable"),
                        "resource_count": result["resource_count"].as_u64().unwrap_or(0),
                    });
                    if let Ok(mut core) = app.core.lock() {
                        core.record_action_entry(
                            "relay_accounts",
                            json!({"resource_status": summary["resource_status"]}),
                        );
                    }
                    return ipc_result(
                        &id,
                        "dispatch",
                        json!({
                            "revision":result["revision"].as_u64().unwrap_or(current),
                            "action_summary":summary,
                        }),
                    );
                }
                let resource_ids = payload
                    .get("resource_ids")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let mode = payload
                    .get("import_mode")
                    .or_else(|| payload.get("mode"))
                    .and_then(Value::as_str)
                    .unwrap_or("linked");
                let body = json!({
                    "account_id": account_id,
                    "resource_ids": resource_ids,
                    "revision": current,
                    "mode": mode,
                });
                let result =
                    match crate::relay::remote::dispatch_import(&app, &headers, &body).await {
                        Ok(result) => result,
                        Err((code, message)) => return ipc_failure(&id, code, message, false),
                    };
                let summary = json!({
                    "imported": result["imported"],
                    "import_mode": result["import_mode"],
                    "resource_count": result["resource_count"],
                    "model_count": result["model_count"],
                });
                return ipc_result(
                    &id,
                    "dispatch",
                    json!({
                        "revision":result["revision"].as_u64().unwrap_or(current),
                        "action_summary":summary,
                    }),
                );
            }
        }
        let provider_auth_action = params["action"]["type"].as_str().and_then(|raw| {
            let normalized = raw
                .trim()
                .replace(['.', '-', '/'], "_")
                .to_ascii_lowercase();
            let operation = match normalized.as_str() {
                "provider_auth_start" | "service_provider_auth_start" => "provider_auth_start",
                "provider_auth_cancel" | "service_provider_auth_cancel" => "provider_auth_cancel",
                "provider_auth_logout" | "service_provider_auth_logout" => "provider_auth_logout",
                "provider_auth_status" | "service_provider_auth_status" => "provider_auth_status",
                "provider_auth_activate"
                | "service_provider_activate"
                | "service_activate_provider"
                | "service_provider_auth_activate" => "provider_auth_activate",
                _ => return None,
            };
            Some((operation, normalized))
        });
        if method == "dispatch"
            && params["action"]["domain"] == "providers_models"
            && let Some((operation, public_operation)) = provider_auth_action
        {
            let mut config = match app.core.lock() {
                Ok(core) => match core.committed_providers() {
                    Ok(config) => config,
                    Err((code, message)) => return ipc_failure(&id, code, message, false),
                },
                Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
            };
            let empty = json!({});
            let mut payload = if params["action"]["payload"].is_object() {
                params["action"]["payload"].clone()
            } else if params["action"]["payload"].is_null() {
                empty
            } else {
                return ipc_failure(
                    &id,
                    "invalid_request",
                    "Invalid operation parameters",
                    false,
                );
            };
            let requested_provider = resolve_auth_provider_id(&config, &payload)
                .or_else(|| {
                    payload["provider_id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|provider| !provider.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if !requested_provider.is_empty() {
                payload["provider_id"] = requested_provider.clone().into();
            }
            let has_account_ref = crate::provider_auth::selected_account_ref(&payload).is_some();
            let auth_start = matches!(
                public_operation.as_str(),
                "provider_auth_start" | "service_provider_auth_start"
            );
            let auth_status = matches!(
                public_operation.as_str(),
                "provider_auth_status" | "service_provider_auth_status"
            );
            let auth_logout = matches!(
                public_operation.as_str(),
                "provider_auth_logout" | "service_provider_auth_logout"
            );

            // Signing in again appends an account to the OpenAI service rather
            // than reusing the provider's first reference: an auth_start that
            // names no account allocates the next reference in the provider
            // before the device challenge begins.
            if auth_start && !has_account_ref && !requested_provider.is_empty() {
                let result = edit_auth_accounts(&app, |doc| {
                    let Some(reference) =
                        crate::providers::append_login_account(doc, &requested_provider)
                    else {
                        return false;
                    };
                    config = doc.clone();
                    payload["account_ref"] = reference.into();
                    true
                });
                if let Err((code, message)) = result {
                    return ipc_failure(&id, code, message, false);
                }
            }

            let logout_all = auth_logout
                && !account_ref_names_account(&payload)
                && config["providers"][requested_provider.as_str()]["x-young-router-provider-auth"]
                    ["kind"]
                    == "openai_login";
            let openai_login_provider = config["providers"][requested_provider.as_str()]["x-young-router-provider-auth"]
                ["kind"]
                == "openai_login";
            let no_openai_accounts = openai_login_provider
                && openai_login_account_refs(&config, &requested_provider).is_empty();
            let result = if (logout_all || auth_status) && !has_account_ref && no_openai_accounts {
                if logout_all {
                    // Every account is already gone; signing out has nothing left
                    // to revoke and answers the same signed-out row.
                }
                Ok(json!({
                    "provider_id": requested_provider,
                    "auth_kind": "openai_login",
                    "auth_status": "signed_out",
                    "configured": false
                }))
            } else if logout_all {
                let references = openai_login_account_refs(&config, &requested_provider);
                for reference in &references {
                    let mut request = payload.clone();
                    request["account_ref"] = reference.clone().into();
                    let _ = app
                        .provider_auth
                        .operation(&config, "provider_auth_logout", &request)
                        .await;
                }
                Ok(json!({
                    "provider_id": requested_provider,
                    "auth_kind": "openai_login",
                    "auth_status": "signed_out",
                    "configured": false
                }))
            } else {
                app.provider_auth
                    .operation(&config, operation, &payload)
                    .await
            };
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    return ipc_failure(&id, "provider_auth_failed", &error.to_string(), false);
                }
            };
            let status = result
                .get("auth_status")
                .or_else(|| result.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("error");
            let provider_id = result["provider_id"]
                .as_str()
                .or_else(|| payload["provider_id"].as_str())
                .unwrap_or_default();
            let account_ref = result["account_ref"]
                .as_str()
                .or_else(|| payload["account_ref"].as_str())
                .unwrap_or_default();
            let auth_kind = result["auth_kind"].as_str().unwrap_or_else(|| {
                config["providers"][provider_id]["x-young-router-provider-auth"]["kind"]
                    .as_str()
                    .unwrap_or("api_key")
            });

            // The account list follows the account itself: a completed sign-in
            // marks that account as serving, a refusal parks it, and signing one
            // account out removes it while the row keeps its other accounts.
            if auth_kind == "openai_login" && (auth_status || auth_logout) {
                let result = edit_auth_accounts(&app, |doc| {
                    if auth_status {
                        return !account_ref.is_empty()
                            && matches!(status, "signed_in" | "signed_out" | "expired")
                            && crate::providers::set_login_account_serving(
                                doc,
                                provider_id,
                                account_ref,
                                status == "signed_in",
                            );
                    }
                    if !logout_all {
                        return !account_ref.is_empty()
                            && crate::providers::remove_login_account(
                                doc,
                                provider_id,
                                account_ref,
                            );
                    }
                    let mut changed = false;
                    for reference in openai_login_account_refs(doc, provider_id) {
                        changed |=
                            crate::providers::remove_login_account(doc, provider_id, &reference);
                    }
                    changed
                });
                if let Err((code, message)) = result {
                    return ipc_failure(&id, code, message, false);
                }
            }

            let mut summary = json!({
                "operation": public_operation,
                "provider_id": provider_id,
                "auth_kind": auth_kind,
                "auth_status": status,
                "configured": result["configured"] == true,
            });
            if operation == "provider_auth_activate" {
                summary["auth_active"] = true.into();
            }
            if !account_ref.is_empty() {
                summary["account_ref"] = account_ref.into();
            }
            for key in ["verification_uri", "user_code", "redirect_uri"] {
                if let Some(value) = result
                    .get(key)
                    .filter(|value| value.as_str().is_some_and(|v| !v.is_empty()))
                {
                    summary[key] = value.clone();
                }
            }
            let current = match app.core.lock() {
                Ok(mut core) => {
                    core.record_action_summary("providers_models", summary.clone());
                    core.rev
                }
                Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
            };
            return ipc_result(
                &id,
                "dispatch",
                json!({"revision":current, "action_summary":summary}),
            );
        }
        if method == "probe" {
            return match crate::probe::run(&app, params).await {
                Ok(result) => ipc_result(&id, "probe", result),
                Err((code, message)) => ipc_failure(&id, code, message, false),
            };
        }
        if method == "dispatch"
            && params["action"]["domain"] == "webdav"
            && let Some(operation) = crate::webdav::sync_action(&params["action"])
        {
            match app.core.lock() {
                Ok(core)
                    if params
                        .get("revision")
                        .is_none_or(|revision| core.revision_is_current(revision)) => {}
                Ok(_) => {
                    return ipc_failure(
                        &id,
                        "revision_conflict",
                        "Configuration changed; reload before editing",
                        false,
                    );
                }
                Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
            };
            return match crate::webdav::sync_live(&app, operation).await {
                Ok(result) => ipc_result(
                    &id,
                    "dispatch",
                    json!({
                        "revision":result["revision"],
                        "action_summary":result["action_summary"],
                    }),
                ),
                Err((code, message)) => ipc_failure(&id, code, message, false),
            };
        }
        if method == "dispatch"
            && params["action"]["domain"] == "logs"
            && params["action"]["payload"]["tab"] == "online-usage"
            && params["action"]["type"].as_str().is_some_and(|operation| {
                matches!(
                    crate::core::normalize_action_name(operation).as_str(),
                    "logs_refresh"
                        | "logs_reload"
                        | "logs_refresh_online_usage"
                        | "logs_set_time_range"
                        | "logs_load_more"
                        | "logs_online_usage_more"
                        | "logs_next_page"
                        | "logs_previous_page"
                        | "logs_first_page"
                        | "logs_last_page"
                        | "logs_goto_page"
                        | "logs_set_page_rows"
                )
            })
        {
            if let Some(revision) = params.get("revision") {
                match app.core.lock() {
                    Ok(core)
                        if revision
                            .as_u64()
                            .is_none_or(|_| core.revision_is_current(revision)) => {}
                    Ok(_) => {
                        return ipc_failure(
                            &id,
                            "revision_conflict",
                            "Configuration changed; reload before editing",
                            false,
                        );
                    }
                    Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
                };
            }
            let app_shared = app.clone();
            return match app
                .activity
                .dispatch_online(
                    &app.admin.log_session(session),
                    &app_shared,
                    &app.file,
                    &params["action"],
                )
                .await
            {
                Ok(result) => ipc_result(&id, "dispatch", result),
                Err((code, message)) => ipc_failure(&id, code, message, false),
            };
        }
        if method == "dispatch"
            && params["action"]["type"].as_str().is_some_and(|action| {
                crate::core::normalize_action_name(action) == "model_list_plugin"
            })
        {
            let _plugin_guard = if params["action"]["payload"]["operation"] == "status" {
                None
            } else {
                Some(app.model_list_plugin_edits.lock().await)
            };
            let (host, operation) = match app.core.lock() {
                Ok(core) => match core.prepare_model_list_plugin(params) {
                    Ok(target) => target,
                    Err((code, message)) => {
                        return ipc_failure(&id, code, message, false);
                    }
                },
                Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
            };
            let home = app.home.clone();
            let managed_host = host.clone();
            let summary = match tokio::task::spawn_blocking(move || {
                crate::model_list_plugin::manage(&home, &managed_host, &operation)
            })
            .await
            {
                Ok(Ok(summary)) => summary,
                Ok(Err(_)) | Err(_) => {
                    return ipc_failure(
                        &id,
                        "plugin_operation_failed",
                        "Model-list-plugin operation failed",
                        false,
                    );
                }
            };
            let committed = match app.core.lock() {
                Ok(mut core) => core.complete_model_list_plugin(&app, &host, summary),
                Err(_) => return ipc_failure(&id, "core_error", "Core unavailable", true),
            };
            return match committed {
                Ok(result) => ipc_result(
                    &id,
                    "dispatch",
                    contract_result("dispatch", params, result, 0),
                ),
                Err((code, message)) => ipc_failure(&id, code, message, false),
            };
        }
        let relay_domains = params.get("domains").and_then(Value::as_array);
        let relay_apply_domains = method == "apply"
            && (params["domain"] == "relay_accounts"
                || relay_domains.is_some_and(|domains| {
                    let mut names: Vec<&str> = domains.iter().filter_map(Value::as_str).collect();
                    names.sort_unstable();
                    names == ["relay_accounts"] || names == ["providers_models", "relay_accounts"]
                }));
        let relay_edit = (method == "dispatch" && params["action"]["domain"] == "relay_accounts")
            || relay_apply_domains
            || (method == "reload"
                && (params["domain"] == "relay_accounts"
                    || params["domains"] == json!(["relay_accounts"])));
        let providers_requested = params["domain"] == "providers_models"
            || relay_domains
                .is_some_and(|domains| domains.iter().any(|name| name == "providers_models"));
        let provider_edit = (method == "dispatch"
            && params["action"]["domain"] == "providers_models")
            || method == "import"
            || (matches!(method, "apply" | "reload") && providers_requested);
        let _guard = if relay_edit || provider_edit {
            Some(app.relay_edits.lock().await)
        } else {
            None
        };
        let selection = method == "dispatch"
            && params["apply"] == true
            && matches!(
                crate::core::normalize_action_name(
                    params["action"]["type"].as_str().unwrap_or_default()
                )
                .as_str(),
                "provider_import_relay_key" | "model_select_relay_resource"
            );
        if (selection || (method == "apply" && (providers_requested || relay_apply_domains)))
            && let Err((code, message)) = crate::relay::remote::prepare_provider_relay_credentials(
                &app,
                providers_requested,
                selection.then_some(params),
            )
            .await
        {
            return ipc_failure(&id, code, message, false);
        }
        if relay_edit
            && method == "apply"
            && let Some(result) =
                crate::relay::remote::mutations::apply(&app, &headers, params).await
        {
            return match result {
                Ok(result) => ipc_result(&id, "apply", result),
                Err((code, message)) => ipc_failure(&id, code, message, false),
            };
        }
        if method == "snapshot" {
            return match read_snapshot(app.clone(), session.to_owned(), params.clone()).await {
                Ok(result) => ipc_result(&id, method, result),
                Err((code, message)) => ipc_failure(&id, code, message, false),
            };
        }
        match run_core_operation(
            app.clone(),
            session.to_owned(),
            method.to_owned(),
            params.clone(),
        )
        .await
        {
            Ok((before_revision, result)) => match result {
                Ok(result) => ipc_result(
                    &id,
                    method,
                    contract_result(method, params, result, before_revision),
                ),
                Err((code, message)) => ipc_failure(&id, code, message, false),
            },
            Err(()) => ipc_failure(&id, "core_error", "Core unavailable", true),
        }
    };
    match journal_owner {
        Some(owner) => journalled_response(owner, operation).await,
        None => operation.await,
    }
}

fn edit_auth_accounts(
    app: &Shared,
    edit: impl FnOnce(&mut Value) -> bool,
) -> Result<(), crate::core::Failure> {
    let mut core = app
        .core
        .lock()
        .map_err(|_| ("core_error", "Core unavailable"))?;
    let mut doc = core.committed_providers()?;
    if edit(&mut doc) {
        core.save_providers(app, doc)?;
        app.activity.publish(core.rev, "provider.auth");
    }
    Ok(())
}

async fn run_core_operation(
    app: Shared,
    session: String,
    method: String,
    params: Value,
) -> Result<(u64, Result<Value, crate::core::Failure>), ()> {
    tokio::task::spawn_blocking(move || {
        let mut core = app.core.lock().map_err(|_| ())?;
        let before_revision = core.rev;
        let result = core.run(&app, &session, &method, &params);
        Ok((before_revision, result))
    })
    .await
    .map_err(|_| ())?
}

async fn read_snapshot(
    app: Shared,
    session: String,
    params: Value,
) -> Result<Value, crate::core::Failure> {
    tokio::task::spawn_blocking(move || crate::core::Core::snapshot(&app, &session, &params))
        .await
        .map_err(|_| ("core_error", "Core unavailable"))?
}

fn normalized_probe_action(operation: &str) -> bool {
    operation
        .trim()
        .replace(['.', '-', '/'], "_")
        .eq_ignore_ascii_case("probe")
}
fn safe_error_message(message: &str) -> String {
    let message = crate::activity::logs::redact_text(message);
    let message = message
        .replace(['\r', '\n', '\0'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if message.is_empty() {
        return "Core operation failed".into();
    }
    let mut out = String::new();
    for character in message.chars() {
        if out.len() + character.len_utf8() > 512 {
            break;
        }
        out.push(character);
    }
    if out.is_empty() {
        "Core operation failed".into()
    } else {
        out
    }
}
fn ipc_result(id: &str, method: &str, result: Value) -> Response {
    match protocol::validate_result(method, &result) {
        Ok(()) => Json(json!({
            "protocol_version": 1,
            "request_id": id,
            "ok": true,
            "result": result
        }))
        .into_response(),
        Err(()) => ipc_failure(
            id,
            "invalid_response",
            &format!("{method} result does not match the Core IPC contract"),
            false,
        ),
    }
}

fn contract_result(method: &str, params: &Value, result: Value, before_revision: u64) -> Value {
    match method {
        "dispatch" => {
            let mut out = serde_json::Map::new();
            out.insert("revision".into(), result["revision"].clone());
            if result["action_summary"].is_object() {
                out.insert("action_summary".into(), result["action_summary"].clone());
            }
            if result["changed"]
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
            {
                out.insert("changed".into(), result["changed"].clone());
            }
            if result["job_id"].as_str().is_some_and(|id| !id.is_empty()) {
                out.insert("job_id".into(), result["job_id"].clone());
            }
            Value::Object(out)
        }
        "apply" => {
            let revision = result["revision"].as_u64().unwrap_or(before_revision);
            let applied = result["applied"].as_bool().unwrap_or(true);
            let completed = result["completed_operations"]
                .as_u64()
                .unwrap_or_else(|| u64::from(revision > before_revision));
            let mut out = json!({
                "revision": revision,
                "applied": applied,
                "status": result["status"]
                    .as_str()
                    .unwrap_or(if applied { "applied" } else { "failed" }),
                "completed_operations": completed,
                "pending_operations": result["pending_operations"].as_u64().unwrap_or(0),
                "issues": result["issues"].as_array().cloned().unwrap_or_default(),
            });
            let domains = result
                .get("domains")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| params.get("domains").and_then(Value::as_array).cloned())
                .or_else(|| {
                    params
                        .get("domain")
                        .and_then(Value::as_str)
                        .map(|domain| vec![domain.into()])
                });
            if let Some(domains) = domains {
                out["domains"] = domains.into();
            }
            out
        }
        "reload" => json!({
            "revision": result["revision"].as_u64().unwrap_or(before_revision)
        }),
        _ => result,
    }
}

pub(crate) fn ipc_error(
    status: StatusCode,
    id: &str,
    code: &str,
    message: &str,
    retryable: bool,
) -> Response {
    let valid_code = !code.is_empty()
        && code.len() <= 64
        && code.as_bytes()[0].is_ascii_lowercase()
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    let valid_message =
        !message.is_empty() && message.len() <= 512 && !message.contains(['\0', '\r', '\n']);
    let (code, message) = if valid_code && valid_message {
        (code, safe_error_message(message))
    } else {
        ("ipc_error", "Core IPC request failed".to_owned())
    };
    let mut response = (
        status,
        Json(json!({
            "protocol_version": 1,
            "request_id": id,
            "ok": false,
            "error": {
                "code": code,
                "message": message,
                "retryable": retryable
            }
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        "application/json; charset=utf-8".parse().unwrap(),
    );
    response
}
pub(crate) fn ipc_unauthorized() -> Response {
    ipc_error(
        StatusCode::UNAUTHORIZED,
        "invalid",
        "unauthorized",
        "Core IPC authentication failed",
        false,
    )
}
pub(crate) fn ipc_route_not_found() -> Response {
    ipc_error(
        StatusCode::NOT_FOUND,
        "invalid",
        "not_found",
        "Core IPC route is unavailable",
        false,
    )
}
fn ipc_failure(id: &str, code: &str, message: &str, retryable: bool) -> Response {
    ipc_error(StatusCode::BAD_REQUEST, id, code, message, retryable)
}

const COMPRESSIBLE_IPC_BYTES: usize = 1024;

fn accepts_gzip(header: &str) -> bool {
    let mut stated = HashMap::new();
    for part in header.split(',') {
        let (token, parameters) = part.split_once(';').unwrap_or((part, ""));
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        let parameters = parameters.trim();
        let quality = if parameters
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("q="))
        {
            match parameters[2..].parse::<f64>() {
                Ok(value) => value,
                Err(_) => continue,
            }
        } else {
            1.0
        };
        stated.insert(token, quality);
    }
    if let Some(quality) = stated.get("gzip") {
        *quality > 0.0
    } else {
        stated.get("*").is_some_and(|quality| *quality > 0.0)
    }
}

async fn compress_ipc_response(response: Response, accept_encoding: &str) -> Response {
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if !json || !accepts_gzip(accept_encoding) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return Response::from_parts(parts, Body::empty());
    };
    if bytes.len() < COMPRESSIBLE_IPC_BYTES {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    if encoder.write_all(&bytes).is_err() {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Ok(compressed) = encoder.finish() else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if compressed.len() >= bytes.len() {
        return Response::from_parts(parts, Body::from(bytes));
    }
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    parts.headers.remove(header::CONTENT_LENGTH);
    if let Ok(length) = HeaderValue::from_str(&compressed.len().to_string()) {
        parts.headers.insert(header::CONTENT_LENGTH, length);
    }
    Response::from_parts(parts, Body::from(compressed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn journal_cancelled_owner_releases_pending_and_waiting_replay() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Arc::new(Admin::open(dir.path(), None, false).unwrap());
        let (claimed, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let admin = admin.clone();
            async move {
                let JournalClaim::Owner(_owner) = admin.claim_journal("cancelled").await else {
                    panic!("first request must own its journal entry");
                };
                claimed.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        ready.await.unwrap();
        let JournalClaim::Pending(state) = admin.claim_journal("cancelled").await else {
            panic!("duplicate request must wait for the owner");
        };
        let mut replay = Box::pin(wait_journal(state));
        assert!(futures_util::poll!(&mut replay).is_pending());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), replay)
                .await
                .expect("cancellation must wake existing replay waiters")
                .is_none()
        );
        assert!(matches!(
            admin.claim_journal("cancelled").await,
            JournalClaim::Owner(_)
        ));
    }

    #[tokio::test]
    async fn journal_cancelled_waiter_does_not_release_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let JournalClaim::Owner(owner) = admin.claim_journal("waiting").await else {
            panic!("first request must own its journal entry");
        };
        let JournalClaim::Pending(state) = admin.claim_journal("waiting").await else {
            panic!("duplicate request must wait for the owner");
        };
        let mut replay = Box::pin(wait_journal(state));
        assert!(futures_util::poll!(&mut replay).is_pending());
        drop(replay);
        assert!(matches!(
            admin.claim_journal("waiting").await,
            JournalClaim::Pending(_)
        ));
        drop(owner);
        assert!(matches!(
            admin.claim_journal("waiting").await,
            JournalClaim::Owner(_)
        ));
    }

    #[tokio::test]
    async fn journal_cancelled_claims_do_not_accumulate_past_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        for index in 0..256 {
            let JournalClaim::Owner(owner) = admin.claim_journal(&format!("cancel-{index}")).await
            else {
                panic!("distinct request must own its journal entry");
            };
            drop(owner);
        }
        assert!(admin.journal.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn journal_unpolled_execution_releases_its_claim_without_starting() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let JournalClaim::Owner(owner) = admin.claim_journal("unpolled").await else {
            panic!("first request must own its journal entry");
        };
        let started = Arc::new(AtomicBool::new(false));
        let operation = journalled_response(owner, {
            let started = started.clone();
            async move {
                started.store(true, Ordering::SeqCst);
                ipc_result("unpolled", "reload", json!({"revision":1}))
            }
        });
        drop(operation);
        assert!(!started.load(Ordering::SeqCst));
        assert!(admin.journal.lock().unwrap().entries.is_empty());
        assert!(matches!(
            admin.claim_journal("unpolled").await,
            JournalClaim::Owner(_)
        ));
    }

    #[tokio::test]
    async fn journal_cancelled_http_waiter_keeps_blocking_write_owned_until_completion() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let JournalClaim::Owner(owner) = admin.claim_journal("blocking-write").await else {
            panic!("first request must own its journal entry");
        };
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, continue_write) = std::sync::mpsc::channel();
        let writes = Arc::new(AtomicUsize::new(0));
        let retained = Arc::new(vec![0_u8; 1024 * 1024]);
        let retained_weak = Arc::downgrade(&retained);
        let waiter = tokio::spawn(journalled_response(owner, {
            let writes = writes.clone();
            async move {
                let _retained = retained;
                tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    continue_write
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .expect("test must release its blocking write");
                    writes.fetch_add(1, Ordering::SeqCst);
                })
                .await
                .unwrap();
                let mut response = ipc_result("blocking-write", "reload", json!({"revision":7}));
                response
                    .headers_mut()
                    .insert("x-journal-test", HeaderValue::from_static("retained"));
                response
            }
        }));
        tokio::time::timeout(std::time::Duration::from_secs(10), ready)
            .await
            .unwrap()
            .unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(retained_weak.upgrade().is_some());
        assert_eq!(writes.load(Ordering::SeqCst), 0);
        let JournalClaim::Pending(replay) = admin.claim_journal("blocking-write").await else {
            panic!("HTTP cancellation must not release an executing write");
        };
        release.send(()).unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(10), wait_journal(replay))
            .await
            .unwrap()
            .expect("detached execution must publish its terminal reply");
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        let decoded: Value = serde_json::from_slice(&reply.bytes).unwrap();
        assert_eq!(decoded["result"]["revision"], 7);
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers["x-journal-test"], "retained");
        let JournalClaim::Complete(stored) = admin.claim_journal("blocking-write").await else {
            panic!("completed write must remain replayable");
        };
        assert!(Arc::ptr_eq(&stored, &reply));
        let response = stored.response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-journal-test"], "retained");
        assert_eq!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
            reply.bytes,
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while retained_weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completed execution must release its captured request state");
    }

    #[tokio::test]
    async fn journal_execution_panic_releases_pending_and_notifies_replay() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let JournalClaim::Owner(owner) = admin.claim_journal("panic").await else {
            panic!("first request must own its journal entry");
        };
        let JournalClaim::Pending(replay) = admin.claim_journal("panic").await else {
            panic!("duplicate must observe the pending owner");
        };
        let response = journalled_response(owner, async {
            panic!("synthetic journal execution failure");
        })
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), wait_journal(replay))
                .await
                .unwrap()
                .is_none()
        );
        assert!(admin.journal.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn journal_pending_capacity_never_evicts_an_executing_owner() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let mut owners = Vec::new();
        for index in 0..JOURNAL_CAPACITY {
            let JournalClaim::Owner(owner) = admin.claim_journal(&format!("active-{index}")).await
            else {
                panic!("each admitted request must have a tracked owner");
            };
            owners.push(owner);
        }
        assert!(matches!(
            admin.claim_journal("overflow").await,
            JournalClaim::Full
        ));
        assert_eq!(
            admin.journal.lock().unwrap().entries.len(),
            JOURNAL_CAPACITY
        );
        assert!(matches!(
            admin.claim_journal("active-0").await,
            JournalClaim::Pending(_)
        ));
        drop(owners);
        assert!(admin.journal.lock().unwrap().entries.is_empty());
        assert!(matches!(
            admin.claim_journal("overflow").await,
            JournalClaim::Owner(_)
        ));
    }

    #[tokio::test]
    async fn journal_completed_replies_stay_bounded_and_replay_errors_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        for index in 0..(JOURNAL_CAPACITY * 2) {
            let id = format!("complete-{index}");
            let JournalClaim::Owner(owner) = admin.claim_journal(&id).await else {
                panic!("completed entries must make room for new owners");
            };
            let response = journalled_response(owner, async move {
                ipc_failure(&id, "revision_conflict", "Configuration changed", false)
            })
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            admin.journal.lock().unwrap().entries.len(),
            JOURNAL_CAPACITY
        );
        let id = format!("complete-{}", JOURNAL_CAPACITY * 2 - 1);
        let JournalClaim::Complete(reply) = admin.claim_journal(&id).await else {
            panic!("latest completed error must remain replayable");
        };
        assert_eq!(reply.response().status(), StatusCode::BAD_REQUEST);
        let decoded: Value = serde_json::from_slice(&reply.bytes).unwrap();
        assert_eq!(decoded["request_id"], id);
        assert_eq!(decoded["error"]["code"], "revision_conflict");
        assert_eq!(decoded["error"]["retryable"], false);
    }

    #[tokio::test]
    async fn journal_replays_exact_status_headers_and_body() {
        const PAYLOAD: &[u8] = b"{ \"ok\" : true, \"result\" : { \"revision\" : 7 } }\n";
        const REPEATED: &str = "x-journal-test";

        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let JournalClaim::Owner(owner) = admin.claim_journal("exact-replay").await else {
            panic!("first request must own its journal entry");
        };
        let JournalClaim::Pending(state) = admin.claim_journal("exact-replay").await else {
            panic!("duplicate request must wait for the owner");
        };
        let mut pending = Box::pin(wait_journal(state));
        assert!(futures_util::poll!(&mut pending).is_pending());

        let original = journalled_response(owner, async {
            let mut response = Response::new(Body::from(PAYLOAD));
            *response.status_mut() = StatusCode::ACCEPTED;
            response
                .headers_mut()
                .append(REPEATED, HeaderValue::from_static("first"));
            response
                .headers_mut()
                .append(REPEATED, HeaderValue::from_static("second"));
            response
        })
        .await;
        let JournalClaim::Complete(cached) = admin.claim_journal("exact-replay").await else {
            panic!("completed request must remain replayable");
        };
        let pending = pending
            .await
            .expect("pending request must receive the reply");
        assert!(Arc::ptr_eq(&pending, &cached));
        for response in [original, pending.response(), cached.response()] {
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert_eq!(
                response
                    .headers()
                    .get_all(REPEATED)
                    .iter()
                    .collect::<Vec<_>>(),
                [
                    &HeaderValue::from_static("first"),
                    &HeaderValue::from_static("second")
                ],
            );
            let bytes = axum::body::to_bytes(response.into_body(), PAYLOAD.len())
                .await
                .unwrap();
            assert_eq!(bytes.as_ref(), PAYLOAD);
        }
    }

    #[tokio::test]
    async fn journal_expiry_and_capacity_release_completed_replies() {
        for expire in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let admin = Admin::open(dir.path(), None, false).unwrap();
            let JournalClaim::Owner(owner) = admin.claim_journal("completed").await else {
                panic!("first request must own its journal entry");
            };
            drop(
                journalled_response(owner, async {
                    ipc_result("completed", "reload", json!({"revision": 1}))
                })
                .await,
            );
            let JournalClaim::Complete(reply) = admin.claim_journal("completed").await else {
                panic!("completed request must remain replayable");
            };
            let retained = Arc::downgrade(&reply);
            drop(reply);
            assert!(retained.upgrade().is_some());

            let mut pending = Vec::new();
            if expire {
                admin.journal.lock().unwrap().entries[0].expires_at = Some(Instant::now());
            } else {
                for index in 0..JOURNAL_CAPACITY - 1 {
                    let JournalClaim::Owner(owner) =
                        admin.claim_journal(&format!("pending-{index}")).await
                    else {
                        panic!("slots below the limit must still be admitted");
                    };
                    pending.push(owner);
                }
                assert!(retained.upgrade().is_some());
            }
            assert!(matches!(
                admin.claim_journal("next").await,
                JournalClaim::Owner(_)
            ));
            assert!(
                retained.upgrade().is_none(),
                "completed reply retained after expiry/eviction (expire={expire})"
            );
        }
    }

    #[tokio::test]
    async fn journal_stale_owner_cannot_complete_or_remove_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        for complete in [false, true] {
            let JournalClaim::Owner(stale) = admin.claim_journal("generation").await else {
                panic!("first request must own its journal entry");
            };
            admin.journal.lock().unwrap().entries.clear();
            let JournalClaim::Owner(replacement) = admin.claim_journal("generation").await else {
                panic!("replacement request must own a new channel");
            };
            if complete {
                stale.complete(JournalReply {
                    status: StatusCode::OK,
                    headers: HeaderMap::new(),
                    bytes: axum::body::Bytes::from_static(b"{}"),
                });
            } else {
                drop(stale);
            }
            assert!(matches!(
                admin.claim_journal("generation").await,
                JournalClaim::Pending(_)
            ));
            drop(replacement);
            assert!(admin.journal.lock().unwrap().entries.is_empty());
        }
    }

    #[tokio::test]
    async fn asset_reads_follow_downstream_demand_and_release_on_disconnect() {
        use futures_util::StreamExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct Reader {
            reads: Arc<AtomicUsize>,
            released: Arc<AtomicBool>,
        }
        impl std::io::Read for Reader {
            fn read(&mut self, chunk: &mut [u8]) -> std::io::Result<usize> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                chunk.fill(17);
                Ok(chunk.len())
            }
        }
        impl Drop for Reader {
            fn drop(&mut self) {
                self.released.store(true, Ordering::SeqCst);
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let body = asset_stream(Reader {
            reads: reads.clone(),
            released: released.clone(),
        });
        let mut stream = body.into_data_stream();
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        let chunk = stream.next().await.unwrap().unwrap();
        assert_eq!(chunk.len(), 64 * 1024);
        assert!(chunk.iter().all(|byte| *byte == 17));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        drop(stream);
        assert!(released.load(Ordering::SeqCst));
    }

    #[test]
    fn provider_auth_identifier_resolution_matches_original_selection_order() {
        let doc = json!({"providers":{
            "codex-one":{"name":"codex-one"},
            "codex-two":{"name":"codex-two"}
        }});
        assert_eq!(
            resolve_auth_provider_id(&doc, &json!({"index":1})),
            Some("codex-two".into())
        );
        assert_eq!(
            resolve_auth_provider_id(&doc, &json!({"provider":{"id":"codex-one"}})),
            Some("codex-one".into())
        );
        assert_eq!(
            resolve_auth_provider_id(&doc, &json!({"target":{"name":"codex-two"}})),
            Some("codex-two".into())
        );
        assert_eq!(
            resolve_auth_provider_id(
                &doc,
                &json!({"provider_id":null,"target":{"provider":"codex-two"}})
            ),
            None
        );
    }

    #[test]
    fn account_reference_presence_matches_original_selection_field() {
        assert!(!account_ref_names_account(&json!({})));
        assert!(!account_ref_names_account(
            &json!({"account_ref":"","credential_ref":"acct-1"})
        ));
        assert!(!account_ref_names_account(
            &json!({"account_ref":null,"credential_ref":"acct-1"})
        ));
        assert!(!account_ref_names_account(&json!({"account_ref":0})));
        assert!(account_ref_names_account(&json!({"account_ref":1})));
        assert!(account_ref_names_account(
            &json!({"credential_ref":"acct-1"})
        ));
    }

    #[test]
    fn event_timeout_matches_the_original_bounds() {
        assert_eq!(event_timeout(f64::NAN), 0.0);
        assert_eq!(event_timeout(f64::NEG_INFINITY), 0.0);
        assert_eq!(event_timeout(f64::INFINITY), 25.0);
        assert_eq!(event_timeout(-1.0), 0.0);
        assert_eq!(event_timeout(12.5), 12.5);
        assert_eq!(event_timeout(99.0), 25.0);
    }

    #[test]
    fn gzip_acceptance_honors_q_values_wildcards_and_invalid_values() {
        assert!(accepts_gzip("gzip"));
        assert!(accepts_gzip("br;q=1, gzip;q=0.5"));
        assert!(accepts_gzip("br;q=0, *;q=0.2"));
        assert!(!accepts_gzip("gzip;q=0"));
        assert!(!accepts_gzip("br, deflate"));
        assert!(!accepts_gzip("gzip;q=bogus"));
        assert!(!accepts_gzip(""));
    }

    #[tokio::test]
    async fn large_json_ipc_bodies_compress_only_when_requested_and_smaller() {
        use flate2::read::GzDecoder;
        use std::io::Read as _;

        let large = Json(json!({"blob":"x".repeat(4096)})).into_response();
        let compressed = compress_ipc_response(large, "gzip").await;
        assert_eq!(compressed.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(compressed.headers()[header::VARY], "Accept-Encoding");
        let body = axum::body::to_bytes(compressed.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut decoder = GzDecoder::new(&body[..]);
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).unwrap();
        let value: Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(value["blob"].as_str().unwrap().len(), 4096);

        let native = Json(json!({"blob":"x".repeat(4096)})).into_response();
        let plain = compress_ipc_response(native, "").await;
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        assert!(plain.headers().get(header::VARY).is_none());

        let small = Json(json!({"ok":true})).into_response();
        let plain = compress_ipc_response(small, "gzip").await;
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
    }

    #[test]
    fn safe_error_message_is_bounded_by_utf8_bytes_and_normalizes_whitespace() {
        let source = "远端 \n".repeat(400);
        let message = safe_error_message(&source);
        assert!(message.len() <= 512);
        assert!(!message.contains(['\n', '\r', '\0']));
        assert_eq!(safe_error_message("  \n  "), "Core operation failed");
        assert_eq!(
            safe_error_message("provider returned api_key=sk-test-secret-12345678"),
            "provider returned api_key=configured"
        );
    }

    #[tokio::test]
    async fn ipc_error_redacts_secrets_before_serializing_the_envelope() {
        use axum::body::to_bytes;

        let response = ipc_error(
            StatusCode::BAD_REQUEST,
            "request-1",
            "provider_error",
            "provider rejected Bearer sk-test-secret-12345678",
            false,
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!body.contains("sk-test-secret-12345678"));
        assert!(!body.contains("Bearer sk-test-secret-12345678"));
        assert!(body.contains("configured"));
        let expanded = format!("token=x {}", "界".repeat(168));
        let response = ipc_error(
            StatusCode::BAD_REQUEST,
            "request-2",
            "provider_error",
            &expanded,
            false,
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let envelope = serde_json::from_slice::<Value>(&bytes).unwrap();
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("token=configured"));
        assert!(message.len() <= 512);
    }

    #[tokio::test]
    async fn invalid_ipc_result_returns_a_safe_failure_envelope() {
        use axum::body::to_bytes;

        let response = ipc_result("invalid-result", "snapshot", json!(["private-marker"]));
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        let decoded: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(decoded["ok"], false);
        assert_eq!(decoded["error"]["code"], "invalid_response");
        assert_eq!(
            decoded["error"]["message"],
            "snapshot result does not match the Core IPC contract"
        );
        assert!(!body.contains("private-marker"));
    }

    #[test]
    fn web_session_store_orders_live_sessions_and_keeps_the_newest_32() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let base = now() + 1000;
        {
            let mut sessions = admin.sessions.lock().unwrap();
            for index in 0..40 {
                let digest = format!("{index:064x}");
                let expiry = base + index;
                sessions.web.insert(digest.clone(), expiry);
                sessions.web_recorded.insert(digest, expiry);
            }
            sessions.web.insert("f".repeat(64), now() - 1);
        }
        admin.save_web_sessions().unwrap();
        let payload: Value = serde_json::from_slice(&fs::read(&admin.store).unwrap()).unwrap();
        assert_eq!(payload["version"], 1);
        let sessions = payload["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 32);
        assert_eq!(sessions[0]["expires_at"], base + 39);
        assert_eq!(sessions[31]["expires_at"], base + 8);
        assert!(
            sessions
                .windows(2)
                .all(|pair| pair[0]["expires_at"].as_i64() >= pair[1]["expires_at"].as_i64())
        );
    }

    #[test]
    fn browser_auth_records_expiry_only_at_the_renewal_interval() {
        let dir = tempfile::tempdir().unwrap();
        let admin = Admin::open(dir.path(), None, false).unwrap();
        let session = "browser-session-token";
        admin.web(session, true).unwrap();
        let digest = key(session);
        let current = now();
        {
            let mut sessions = admin.sessions.lock().unwrap();
            sessions.web.insert(digest.clone(), current + WEB);
            sessions
                .web_recorded
                .insert(digest.clone(), current + WEB - 3601);
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("web-session={session}")).unwrap(),
        );
        assert!(
            admin
                .auth_session(&headers)
                .is_some_and(|(_, browser)| browser)
        );
        let persisted: Value = serde_json::from_slice(&fs::read(&admin.store).unwrap()).unwrap();
        assert_eq!(persisted["sessions"][0]["digest"], digest);
        assert!(persisted["sessions"][0]["expires_at"].as_i64().unwrap() >= current + WEB);

        {
            let mut sessions = admin.sessions.lock().unwrap();
            sessions.web_cookie_sent.insert(digest.clone(), current);
        }
        assert!(!admin.refresh_web_cookie(session));
        {
            let mut sessions = admin.sessions.lock().unwrap();
            sessions
                .web_cookie_sent
                .insert(digest, current - WEB_SESSION_PERSIST_INTERVAL);
        }
        assert!(admin.refresh_web_cookie(session));
        assert!(!admin.refresh_web_cookie(session));
    }
}

fn openai_login_account_refs(doc: &Value, provider_id: &str) -> Vec<String> {
    crate::providers::provider_account_refs(doc, provider_id)
}

fn resolve_auth_provider_id(doc: &Value, payload: &Value) -> Option<String> {
    fn select(value: &Value) -> Option<&Value> {
        const KEYS: [&str; 5] = ["provider_id", "provider", "name", "id", "index"];
        let map = value.as_object()?;
        KEYS.iter().find_map(|key| map.get(*key))
    }

    let direct = select(payload).or_else(|| {
        payload
            .get("target")
            .filter(|target| target.is_object())
            .and_then(select)
    })?;
    let providers = doc["providers"].as_object()?;
    if let Some(index) = direct.as_u64() {
        return usize::try_from(index)
            .ok()
            .and_then(|index| providers.keys().nth(index))
            .cloned();
    }
    let identifier = if let Some(object) = direct.as_object() {
        object
            .get("id")
            .or_else(|| object.get("name"))
            .and_then(Value::as_str)?
    } else {
        direct.as_str()?
    };
    providers.iter().find_map(|(key, provider)| {
        (key == identifier
            || provider["name"].as_str() == Some(identifier)
            || provider["id"].as_str() == Some(identifier))
        .then(|| key.clone())
    })
}

fn account_ref_names_account(payload: &Value) -> bool {
    match payload
        .get("account_ref")
        .or_else(|| payload.get("credential_ref"))
    {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.trim().is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}
