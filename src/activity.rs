use crate::core::Failure;
use crate::launcher_settings::RECENT_REQUESTS_LOG_ENV;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Notify;
pub(crate) mod logs;
mod scheduled;
pub(crate) use logs::safe_public_value;
pub use scheduled::{Outcome, TaskId, TaskResult};
const DEFAULT_LOG_LIMIT: usize = 10_000;
const SUBSCRIPTION_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const JOB_QUEUE_LIMIT: usize = 128;
const JOB_QUEUE_BYTES: usize = 8 * 1024 * 1024;

fn log_action_operation(action_type: &str) -> Option<String> {
    crate::core::normalize_action_name(action_type)
        .strip_prefix("logs_")
        .map(str::to_owned)
}

fn default_requests_log_path(root: &Path) -> PathBuf {
    if root
        .file_name()
        .is_some_and(|name| name == ".litellm-runtime")
    {
        if let Some(install_root) = root.parent() {
            return install_root.join("recent-requests.jsonl");
        }
    }
    root.join("recent-requests.jsonl")
}

fn requests_log_path(root: &Path) -> PathBuf {
    std::env::var_os(RECENT_REQUESTS_LOG_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_requests_log_path(root))
}
#[derive(Clone)]
pub struct Event {
    pub kind: &'static str,
    pub revision: u64,
    pub job_id: Option<String>,
    pub state: Option<String>,
    pub result: Option<Value>,
    pub topics: Option<Vec<String>>,
}

#[derive(Clone)]
struct Subscription {
    owner: String,
    topics: Option<Vec<String>>,
    queue: Arc<Mutex<Queue>>,
    wakeup: Arc<Notify>,
}

struct QueuedJob {
    event: Arc<Event>,
    bytes: usize,
}

struct Queue {
    events: VecDeque<Event>,
    jobs: VecDeque<QueuedJob>,
    job_bytes: usize,
    needs_resync: bool,
    last_poll: std::time::Instant,
    retired: bool,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            events: VecDeque::new(),
            jobs: VecDeque::new(),
            job_bytes: 0,
            needs_resync: false,
            last_poll: std::time::Instant::now(),
            retired: false,
        }
    }
}

impl Queue {
    fn expired(&self, now: std::time::Instant) -> bool {
        self.retired || now.saturating_duration_since(self.last_poll) >= SUBSCRIPTION_IDLE_TIMEOUT
    }

    // Move retained payloads out so they are freed after releasing the queue lock.
    fn retire(&mut self) -> Self {
        let retained = std::mem::take(self);
        self.retired = true;
        retained
    }
}

// Measure the encoded payload once, outside subscription/queue locks, without
// allocating a serialized copy. Stop counting as soon as the budget is exceeded.
fn job_event_bytes(event: &Event) -> usize {
    struct Size(usize);
    impl std::io::Write for Size {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            if self.0 > JOB_QUEUE_BYTES {
                return Err(std::io::Error::other("job queue payload budget exceeded"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut size = Size(
        event.job_id.as_ref().map_or(0, String::len) + event.state.as_ref().map_or(0, String::len),
    );
    if let Some(result) = &event.result
        && serde_json::to_writer(&mut size, result).is_err()
    {
        return JOB_QUEUE_BYTES + 1;
    }
    size.0
}
#[derive(Default, Clone)]
struct Tab {
    revision: u64,
    filter: String,
    time_zone: Option<chrono_tz::Tz>,
    limit: usize,
    page_rows: usize,
    paused: bool,
    available: bool,
    line_count: usize,
    cleared: bool,
    clear_cursor: Option<logs::SourceCursor>,
    source_signature: Option<Value>,
    last_log: Option<Arc<Value>>,
    last_view_at: Option<std::time::Instant>,
}
#[derive(Default)]
struct OnlineState {
    revision: u64,
    generation: u64,
    sources: Vec<Value>,
    source_id: String,
    records: Vec<Value>,
    reason: String,
    total: usize,
    page: usize,
    page_rows: usize,
    requested_rows: usize,
    complete: bool,
    since: Option<f64>,
    until: Option<f64>,
    refreshed: bool,
    cleared: bool,
    time_zone: Option<chrono_tz::Tz>,
}
// The data sources are shared, but each authenticated viewer owns their
// filters, pagination, and the resulting snapshots.
#[derive(Default)]
pub(crate) struct LogSession {
    tabs: Mutex<HashMap<&'static str, Tab>>,
    online: Mutex<OnlineState>,
    revision: AtomicU64,
}
tokio::task_local! {
    // Scoped to the assistant run including stream consumption and cancellation.
    pub(crate) static PRIVATE_CHAT: ();
}

pub struct Activity {
    pub scheduled: scheduled::Scheduled,
    subscriptions: Mutex<HashMap<String, Subscription>>,
    published: Mutex<Option<u64>>,
    last_projection: Mutex<Option<Value>>,
    config_path: Mutex<PathBuf>,
    runtime_settings_path: PathBuf,
    requests_log: PathBuf,
    service_log: PathBuf,
    actions_log: PathBuf,
    recovery_path: PathBuf,
    cooldowns_path: PathBuf,
    runtime_settings: Mutex<logs::RuntimeSettingsCache>,
    request_tail: Mutex<Option<logs::RequestTail>>,
    trace_tail: Mutex<Option<logs::TraceTail>>,
}
impl Activity {
    pub fn new(root: &Path) -> Self {
        let paths = logs::Paths::resolve(root);
        Self {
            scheduled: scheduled::Scheduled::open(&logs::install_root(root)),
            subscriptions: Default::default(),
            published: Mutex::new(None),
            last_projection: Mutex::new(None),
            config_path: Mutex::new(paths.config_path),
            runtime_settings_path: paths.runtime_settings_path,
            requests_log: requests_log_path(root),
            service_log: paths.service_log,
            actions_log: paths.actions_log,
            recovery_path: paths.recovery_path,
            cooldowns_path: paths.cooldowns_path,
            runtime_settings: Mutex::new(Default::default()),
            request_tail: Mutex::new(None),
            trace_tail: Mutex::new(None),
        }
    }
    pub fn record(&self, tab: &'static str, mut record: Value) {
        // Assistant requests share the gateway but must not persist transcript
        // previews, tool payloads or arbitrary strings echoed by an upstream.
        if PRIVATE_CHAT.try_with(|_| ()).is_ok() && matches!(tab, "route-trace" | "requests") {
            let Some(fields) = record.as_object_mut() else {
                return;
            };
            // selected_deployment is built from the chosen Route. Only lift its
            // canonical ID; the nested descriptor also contains account and URL data.
            if tab == "route-trace"
                && fields.get("event").and_then(Value::as_str) == Some("selected_deployment")
                && let Some(id) = fields.get("deployment").and_then(|d| d["id"].as_str())
            {
                fields.insert("deployment_id".into(), Value::String(id.to_owned()));
            }
            fields.retain(|key, value| match key.as_str() {
                "event" | "request_id" | "model_group" | "public_model" | "deployment_id"
                | "status" | "call_type" | "client_surface" | "upstream_surface" | "ts"
                | "attempt_outcome" | "freeId" | "paidId" | "free_id" | "paid_id"
                | "account_ref" | "api_key_name" => value.is_string(),
                "duration_ms"
                | "status_code"
                | "attempts"
                | "dispatch_ms"
                | "time_to_first_token_ms"
                | "token_generation_start_ms"
                | "token_generation_end_ms" => value.is_number(),
                "stream" | "upstream_stream" => value.is_boolean(),
                "upstream_format" => matches!(value.as_str(), Some("sse" | "json")),
                // Keep usage accounting from request_log::usage_summary, but
                // never an unrecognized or upstream-provided usage object.
                "usage" if tab == "requests" => value.as_object().is_some_and(|usage| {
                    usage.iter().all(|(key, value)| {
                        value.is_number()
                            && matches!(
                                key.as_str(),
                                "input_tokens"
                                    | "output_tokens"
                                    | "total_tokens"
                                    | "cache_read_tokens"
                                    | "cache_write_tokens"
                            )
                    })
                }),
                _ => false,
            });
        }
        self.record_builtin(tab, record);
    }
    pub fn view(&self, session: &LogSession, p: &Value) -> Result<Value, Failure> {
        let tab = p["tab"].as_str().unwrap_or("");
        if tab == "scheduled-tasks" {
            return Ok(self.scheduled.view(&p["revision"]));
        }
        let time_zone = logs::filter_time_zone(p)?;
        if tab == "online-usage" {
            return Ok(self.view_online(session, p, time_zone));
        }
        let tab: &'static str = match tab {
            "service" => "service",
            "actions" => "actions",
            "requests" => "requests",
            "route-trace" => "route-trace",
            "recovery" => "recovery",
            _ => return Err(("logs_unavailable", "Log tab is invalid")),
        };
        self.view_builtin(session, tab, p, time_zone)
    }
    pub fn set_online_sources(&self, session: &LogSession, config: &Path) {
        *self.config_path.lock().unwrap() = config.to_path_buf();
        let sources = crate::online_usage::sources(config);
        let mut online = session.online.lock().unwrap();
        if online.sources != sources {
            online.sources = sources;
            online.revision += 1;
        }
    }
    fn online_page_size(online: &OnlineState) -> usize {
        if online.requested_rows > 0 {
            online.requested_rows
        } else if online.page_rows > 0 {
            online.page_rows
        } else {
            300
        }
    }
    fn online_applied_rows(online: &OnlineState) -> usize {
        let requested = Self::online_page_size(online);
        if online.page_rows == 0 {
            requested
        } else {
            online.page_rows.min(requested).max(1)
        }
    }
    fn online_metrics(
        &self,
        online: &OnlineState,
        filter: &str,
    ) -> (Vec<Value>, usize, usize, usize, usize) {
        let mut records = if online.cleared {
            Vec::new()
        } else {
            crate::online_usage::filter_records(
                &online.records,
                filter,
                online.since,
                online.until,
                online.time_zone,
            )
            .into_iter()
            .map(|record| logs::safe_public_value(&record))
            .collect()
        };
        records.sort_by(|left, right| {
            left["timestamp"]
                .as_str()
                .unwrap_or_default()
                .cmp(right["timestamp"].as_str().unwrap_or_default())
        });
        let narrowed =
            !filter.trim().is_empty() || online.since.is_some() || online.until.is_some();
        let total = if online.cleared {
            0
        } else if narrowed {
            records.len()
        } else {
            online.total
        };
        let page_rows = Self::online_applied_rows(online);
        let page_count = if total == 0 {
            1
        } else {
            total.div_ceil(page_rows).max(1)
        };
        let page = online.page.max(1).min(page_count);
        (
            records,
            total,
            page,
            page_count,
            total.saturating_sub(page.saturating_mul(page_rows)),
        )
    }
    fn view_online(
        &self,
        session: &LogSession,
        p: &Value,
        time_zone: Option<chrono_tz::Tz>,
    ) -> Value {
        let (filter, paused, limit) = {
            let tabs = session.tabs.lock().unwrap();
            let tab = tabs.get("online-usage");
            (
                tab.map(|tab| tab.filter.clone()).unwrap_or_default(),
                tab.is_some_and(|tab| tab.paused),
                tab.map_or(DEFAULT_LOG_LIMIT, |tab| {
                    if tab.limit == 0 {
                        DEFAULT_LOG_LIMIT
                    } else {
                        tab.limit
                    }
                }),
            )
        };
        let mut online = session.online.lock().unwrap();
        if online.time_zone != time_zone {
            online.time_zone = time_zone;
            online.revision += 1;
        }
        let changed = p["revision"] != online.revision;
        let log = if changed {
            let (records, total, page, page_count, remaining) =
                self.online_metrics(&online, &filter);
            let page_rows = Self::online_applied_rows(&online);
            json!({
                "tab": "online-usage",
                "available": online.refreshed,
                "paused": paused,
                "line_count": records.len(),
                "records": records,
                "filter": filter,
                "limit": limit,
                "sources": online
                    .sources
                    .iter()
                    .map(|source| json!({
                        "id": source["id"],
                        "label": source["label"],
                    }))
                    .collect::<Vec<_>>(),
                "source_id": online.source_id,
                "reason": online.reason,
                "total": total,
                "page": page,
                "page_count": page_count,
                "page_rows": page_rows,
                "remaining": remaining,
            })
        } else {
            Value::Null
        };
        json!({"changed":changed,"revision":online.revision,"log":log})
    }
    pub fn summary(&self, session: &LogSession) -> Value {
        let mut summary = serde_json::Map::new();
        for tab in ["service", "actions", "requests", "route-trace", "recovery"] {
            summary.insert(tab.to_owned(), self.builtin_metadata(session, tab));
        }
        summary.insert("scheduled-tasks".into(), self.scheduled.metadata());

        let tabs = session.tabs.lock().unwrap();
        let online_filter = tabs
            .get("online-usage")
            .map(|tab| tab.filter.clone())
            .unwrap_or_default();
        let online_paused = tabs.get("online-usage").is_some_and(|tab| tab.paused);
        let online_limit = tabs.get("online-usage").map_or(DEFAULT_LOG_LIMIT, |tab| {
            if tab.limit == 0 {
                DEFAULT_LOG_LIMIT
            } else {
                tab.limit
            }
        });
        drop(tabs);
        let online = session.online.lock().unwrap();
        let (records, _, _, _, _) = self.online_metrics(&online, &online_filter);
        summary.insert(
            "online-usage".into(),
            json!({
                "tab": "online-usage",
                "available": online.refreshed,
                "paused": online_paused,
                "line_count": records.len(),
                "filter": online_filter,
                "limit": online_limit,
            }),
        );
        Value::Object(summary)
    }
    pub fn domain_snapshot(&self, session: &LogSession) -> Value {
        let revision = session.revision.load(Ordering::Relaxed);
        json!({
            "domain": "logs",
            "revision": revision,
            "tabs": self.summary(session),
        })
    }
    pub fn dispatch(&self, session: &LogSession, action: &Value) -> Result<Value, Failure> {
        let action_type = action["type"]
            .as_str()
            .ok_or(("invalid_action", "Log action is unavailable"))?;
        let operation = log_action_operation(action_type)
            .ok_or(("invalid_action", "Log action is unavailable"))?;
        let payload = action.get("payload").unwrap_or(&Value::Null);
        let tab = payload["tab"].as_str().unwrap_or_default();
        if tab == "online-usage" {
            return self.dispatch_online_controls(session, &operation, payload);
        }
        let tab: &'static str = match tab {
            "service" => "service",
            "actions" => "actions",
            "requests" => "requests",
            "route-trace" => "route-trace",
            "recovery" => "recovery",
            _ => return Err(("logs_unavailable", "Log tab is invalid")),
        };
        self.dispatch_builtin(session, &operation, payload, tab)
    }
    fn dispatch_online_controls(
        &self,
        session: &LogSession,
        operation: &str,
        payload: &Value,
    ) -> Result<Value, Failure> {
        let tab = "online-usage";
        let mut revision = {
            let mut tabs = session.tabs.lock().unwrap();
            let t = tabs.entry(tab).or_default();
            if t.limit == 0 {
                t.limit = DEFAULT_LOG_LIMIT;
            }
            match operation {
                "set_filter" | "filter" => {
                    let value = if let Some(value) = payload.get("filter") {
                        value
                    } else if let Some(value) = payload.get("query") {
                        value
                    } else {
                        &Value::String(String::new())
                    };
                    let filter = value
                        .as_str()
                        .ok_or(("invalid_filter", "Log filter is invalid"))?;
                    if filter.chars().count() > 256 {
                        return Err(("invalid_filter", "Log filter is invalid"));
                    }
                    t.filter = filter.trim().to_owned();
                }
                "set_limit" | "limit" => {
                    let limit = payload["limit"]
                        .as_u64()
                        .filter(|limit| (1..=100_000).contains(limit))
                        .ok_or(("invalid_limit", "Log line limit is invalid"))?;
                    t.limit = limit as usize;
                    t.page_rows = 0;
                }
                "pause" => t.paused = true,
                "resume" => t.paused = false,
                "clear" => {}
                "refresh"
                | "reload"
                | "refresh_online_usage"
                | "set_time_range"
                | "load_more"
                | "online_usage_more"
                | "next_page"
                | "previous_page"
                | "first_page"
                | "last_page"
                | "goto_page"
                | "set_page_rows" => {}
                "record_menu_action" | "clear_recovery_and_cooldowns" | "load_older" | "older" => {
                    return Err(("logs_unavailable", "Log tab is invalid"));
                }
                _ => return Err(("invalid_action", "Log action is unavailable")),
            }
            t.revision += 1;
            t.revision
        };
        if matches!(
            operation,
            "set_filter" | "filter" | "pause" | "resume" | "clear"
        ) {
            let mut online = session.online.lock().unwrap();
            match operation {
                "set_filter" | "filter" | "resume" => online.cleared = false,
                "clear" => online.cleared = true,
                _ => {}
            }
            online.revision += 1;
            revision = online.revision;
        }
        session.revision.fetch_add(1, Ordering::Relaxed);
        Ok(json!({"revision":revision}))
    }
    pub async fn dispatch_online(
        &self,
        session: &LogSession,
        app: &crate::Shared,
        config: &Path,
        action: &Value,
    ) -> Result<Value, Failure> {
        *self.config_path.lock().unwrap() = config.to_path_buf();
        let operation = action["type"]
            .as_str()
            .and_then(log_action_operation)
            .ok_or(("invalid_action", "Log action is unavailable"))?;
        let payload = action.get("payload").unwrap_or(&Value::Null);
        if payload["tab"] != "online-usage" {
            return Err(("logs_unavailable", "Log tab is invalid"));
        }
        if !matches!(
            operation.as_str(),
            "refresh"
                | "reload"
                | "refresh_online_usage"
                | "set_time_range"
                | "load_more"
                | "online_usage_more"
                | "next_page"
                | "previous_page"
                | "first_page"
                | "last_page"
                | "goto_page"
                | "set_page_rows"
        ) {
            return Err(("invalid_action", "Log action is unavailable"));
        }
        let configured_sources = crate::online_usage::sources(config);
        let request = {
            let mut online = session.online.lock().unwrap();
            if online.sources != configured_sources {
                online.sources = configured_sources;
                online.revision += 1;
            }
            let mut source_changed = false;
            if let Some(source) = payload.get("source_id").or_else(|| payload.get("source")) {
                if source.is_null() {
                } else if let Some(source) = source.as_str() {
                    let source: String = source.trim().chars().take(64).collect();
                    if online.source_id != source {
                        source_changed = true;
                        online.source_id = source;
                        online.page = 1;
                    }
                } else {
                    return Err(("invalid_source", "Usage source is invalid"));
                }
            }
            match operation.as_str() {
                "set_time_range" => {
                    let since = time_bound(&payload["since"])?;
                    let until = time_bound(&payload["until"])?;
                    if since.is_some_and(|start| until.is_some_and(|end| start > end)) {
                        return Err(("invalid_time_range", "Log time range is invalid"));
                    }
                    online.since = since;
                    online.until = until;
                    online.page = 1;
                }
                "set_page_rows" => {
                    let rows = payload
                        .get("rows_per_page")
                        .or_else(|| payload.get("limit"))
                        .and_then(Value::as_u64)
                        .filter(|rows| (20..=100_000).contains(rows))
                        .ok_or(("invalid_page_size", "Log page size is invalid"))?
                        as usize;
                    online.requested_rows = rows;
                    online.page = 1;
                }
                "goto_page" => {
                    online.page = payload["page"]
                        .as_u64()
                        .filter(|page| *page >= 1)
                        .ok_or(("invalid_page", "Log page is invalid"))?
                        as usize;
                }
                "last_page" => {
                    let rows = Self::online_applied_rows(&online);
                    online.page = if online.total == 0 {
                        1
                    } else {
                        online.total.div_ceil(rows).max(1)
                    };
                }
                "next_page" | "load_more" | "online_usage_more" => {
                    online.page = online.page.max(1).saturating_add(1);
                }
                "previous_page" => {
                    online.page = online.page.max(2).saturating_sub(1);
                }
                "first_page" => online.page = 1,
                _ => {}
            }
            online.generation = online.generation.wrapping_add(1);
            online.revision += 1;
            if online.source_id.is_empty() {
                online.records.clear();
                online.reason.clear();
                online.total = 0;
                online.page = 1;
                online.page_rows = Self::online_page_size(&online);
                online.complete = true;
                online.refreshed = true;
                online.cleared = false;
                session.revision.fetch_add(1, Ordering::Relaxed);
                return Ok(json!({"revision":online.revision}));
            }
            (
                online.generation,
                online.source_id.clone(),
                online.page.max(1),
                Self::online_page_size(&online),
                source_changed,
            )
        };
        let (mut result, expired_accounts) = crate::online_usage::collect_managed(
            config,
            Some(&request.1),
            request.2,
            Some(request.3),
        )
        .await;
        if !expired_accounts.is_empty() {
            let mut renewed = false;
            for account_id in expired_accounts {
                if crate::relay::remote::login::relogin_saved_password(app, &account_id)
                    .await
                    .is_ok()
                {
                    renewed = true;
                }
            }
            if renewed {
                (result, _) = crate::online_usage::collect_managed(
                    config,
                    Some(&request.1),
                    request.2,
                    Some(request.3),
                )
                .await;
            }
        }
        let mut online = session.online.lock().unwrap();
        if online.generation != request.0 {
            session.revision.fetch_add(1, Ordering::Relaxed);
            return Ok(json!({"revision":online.revision}));
        }
        let reason = result["reason"].as_str().unwrap_or_default().to_owned();
        let transient = matches!(
            reason.as_str(),
            crate::online_usage::REASON_UNAVAILABLE
                | crate::online_usage::REASON_UNSUPPORTED
                | "Online usage logs are unavailable."
        );
        if transient && online.source_id == request.1 && !online.records.is_empty() && !request.4 {
            online.reason = reason;
            online.refreshed = true;
            online.revision += 1;
            session.revision.fetch_add(1, Ordering::Relaxed);
            return Ok(json!({"revision":online.revision}));
        }
        online.records = result["records"].as_array().cloned().unwrap_or_default();
        online.reason = reason;
        online.total = result["total"].as_u64().unwrap_or(0) as usize;
        online.page = result["page"].as_u64().unwrap_or(request.2 as u64) as usize;
        online.page_rows = result["page_rows"].as_u64().unwrap_or(0) as usize;
        online.complete = result["complete"] == true;
        if let Some(source_id) = result["source_id"]
            .as_str()
            .filter(|source_id| !source_id.is_empty())
        {
            online.source_id = source_id.to_owned();
        }
        online.refreshed = true;
        online.cleared = false;
        online.revision += 1;
        session.revision.fetch_add(1, Ordering::Relaxed);
        Ok(json!({"revision":online.revision}))
    }
    pub fn subscribe(&self, s: &str, p: &Value) -> Result<Value, Failure> {
        let topics = p.get("topics").map(|topics| {
            topics
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
        // Reclaim idle subscriptions before enforcing the existing subscriber cap.
        self.active_subscriptions();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut subs = self.subscriptions.lock().unwrap();
        if subs.len() >= 1024 {
            return Err(("invalid_subscription", "Invalid topics"));
        }
        subs.insert(
            id.clone(),
            Subscription {
                owner: s.to_owned(),
                topics,
                queue: Default::default(),
                wakeup: Arc::new(Notify::new()),
            },
        );
        Ok(json!({"subscription_id":id}))
    }
    pub fn remove(&self, s: &str) {
        for (id, sub) in self.active_subscriptions() {
            if sub.owner == s {
                let retained = sub.queue.lock().unwrap().retire();
                self.forget_subscription(&id, &sub);
                drop(retained);
            }
        }
    }
    fn forget_subscription(&self, id: &str, sub: &Subscription) {
        let removed = {
            let mut subs = self.subscriptions.lock().unwrap();
            if subs
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(&current.queue, &sub.queue))
            {
                subs.remove(id)
            } else {
                None
            }
        };
        sub.wakeup.notify_waiters();
        drop(removed);
    }
    fn active_subscriptions(&self) -> Vec<(String, Subscription)> {
        let subscriptions = self
            .subscriptions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, sub)| (id.clone(), sub.clone()))
            .collect::<Vec<_>>();
        let now = std::time::Instant::now();
        subscriptions
            .into_iter()
            .filter(|(id, sub)| {
                let retained = {
                    let mut queue = sub.queue.lock().unwrap();
                    queue.expired(now).then(|| queue.retire())
                };
                if let Some(retained) = retained {
                    self.forget_subscription(id, sub);
                    drop(retained);
                    false
                } else {
                    true
                }
            })
            .collect()
    }
    pub fn publish(&self, rev: u64, method: &str) {
        let _ = method;
        let kind = {
            let mut published = self.published.lock().unwrap();
            let kind = if published.is_none() {
                "snapshot"
            } else {
                "state"
            };
            *published = Some(rev);
            kind
        };
        self.enqueue(Event {
            kind,
            revision: rev,
            job_id: None,
            state: None,
            result: None,
            topics: None,
        });
    }
    pub fn publish_job(&self, rev: u64, job_id: String, state: &str, result: Option<Value>) {
        self.enqueue(Event {
            kind: "job",
            revision: rev,
            job_id: Some(job_id),
            state: Some(state.to_owned()),
            result,
            topics: None,
        });
    }
    fn enqueue(&self, event: Event) {
        let bytes = if event.kind == "job" {
            job_event_bytes(&event)
        } else {
            0
        };
        let event = Arc::new(event);
        for (id, sub) in self.active_subscriptions() {
            if let Some(topics) = &sub.topics {
                let wanted = if event.kind == "state" {
                    topics
                        .iter()
                        .any(|topic| matches!(topic.as_str(), "patch" | "resync"))
                } else {
                    topics.iter().any(|topic| topic == event.kind)
                };
                if !wanted {
                    continue;
                }
            }
            let mut queue = sub.queue.lock().unwrap();
            if queue.expired(std::time::Instant::now())
                || (event.kind == "job"
                    && (queue.jobs.len() >= JOB_QUEUE_LIMIT
                        || bytes > JOB_QUEUE_BYTES.saturating_sub(queue.job_bytes)))
            {
                // Terminal job results have no authoritative reread. Never drop
                // one and leave the stream healthy, or imply resync recovers it:
                // retire the stream so poll reports the existing subscription_gone.
                let retained = queue.retire();
                drop(queue);
                self.forget_subscription(&id, &sub);
                drop(retained);
                continue;
            }
            if event.kind == "job" {
                queue.jobs.push_back(QueuedJob {
                    event: event.clone(),
                    bytes,
                });
                queue.job_bytes += bytes;
            } else if !queue.needs_resync {
                if queue.events.len() >= 32 {
                    queue.needs_resync = true;
                } else {
                    let mut queued = event.as_ref().clone();
                    queued.topics = sub.topics.clone();
                    queue.events.push_back(queued);
                }
            }
            drop(queue);
            sub.wakeup.notify_one();
        }
    }
    pub async fn poll(&self, s: &str, id: &str, timeout: f64) -> Option<Option<Event>> {
        let sub = {
            let subs = self.subscriptions.lock().unwrap();
            subs.get(id).filter(|v| v.owner == s)?.clone()
        };
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs_f64(timeout.max(0.0));
        loop {
            let notified = sub.wakeup.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut queue = sub.queue.lock().unwrap();
                let now = std::time::Instant::now();
                if queue.expired(now) {
                    let retained = queue.retire();
                    drop(queue);
                    self.forget_subscription(id, &sub);
                    drop(retained);
                    return None;
                }
                queue.last_poll = now;
                if let Some(job) = queue.jobs.pop_front() {
                    queue.job_bytes -= job.bytes;
                    drop(queue);
                    // A shared result may be large; clone only after unlocking.
                    return Some(Some(Arc::unwrap_or_clone(job.event)));
                }
                if queue.needs_resync {
                    queue.needs_resync = false;
                    queue.events.clear();
                    if sub
                        .topics
                        .as_ref()
                        .is_none_or(|topics| topics.iter().any(|topic| topic == "resync"))
                    {
                        return Some(Some(Event {
                            kind: "resync",
                            revision: self.published.lock().unwrap().unwrap_or(0),
                            job_id: None,
                            state: None,
                            result: None,
                            topics: sub.topics.clone(),
                        }));
                    }
                }
                if let Some(event) = queue.events.pop_front() {
                    return Some(Some(event));
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Some(None);
            }
            // Recheck retirement even when the wait times out concurrently.
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }
    pub fn transition(
        &self,
        snapshot: Value,
        prefer_snapshot: bool,
        resync: bool,
    ) -> Option<Value> {
        let revision = snapshot["projected_revision"]
            .as_u64()
            .or_else(|| snapshot["revision"].as_u64())
            .unwrap_or_default();
        let mut cache = self.last_projection.lock().unwrap();
        if prefer_snapshot {
            *cache = Some(snapshot.clone());
            return Some(json!({
                "protocol_version": 1,
                "event": "snapshot",
                "revision": revision,
                "snapshot": snapshot
            }));
        }
        if cache.is_none() {
            *cache = Some(snapshot);
            return Some(json!({
                "protocol_version": 1,
                "event": "resync",
                "revision": revision
            }));
        }
        if resync {
            *cache = Some(snapshot);
            return Some(json!({
                "protocol_version": 1,
                "event": "resync",
                "revision": revision
            }));
        }
        let previous = cache.as_ref().unwrap();
        match patch_event(previous, &snapshot) {
            Ok(Some(event)) => {
                *cache = Some(snapshot);
                Some(event)
            }
            Ok(None) => None,
            Err(()) => {
                let base = projection_revision(previous);
                *cache = Some(snapshot);
                if revision < base {
                    None
                } else {
                    Some(json!({
                        "protocol_version": 1,
                        "event": "resync",
                        "revision": revision
                    }))
                }
            }
        }
    }
}

fn projection_revision(snapshot: &Value) -> u64 {
    snapshot["projected_revision"]
        .as_u64()
        .or_else(|| snapshot["revision"].as_u64())
        .unwrap_or_default()
}

fn entity_rows(projection: &Value) -> Vec<(String, Value)> {
    projection["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str().or_else(|| row["name"].as_str())?.trim();
            (!id.is_empty()).then(|| (id.to_owned(), row.clone()))
        })
        .collect()
}

fn provider_patch(previous: &Value, current: &Value) -> (Vec<Value>, Map<String, Value>, bool) {
    let before = entity_rows(previous);
    let after = entity_rows(current);
    let mut ops = Vec::new();
    for (id, row) in &after {
        if before
            .iter()
            .find(|(old, _)| old == id)
            .is_none_or(|(_, old)| old != row)
        {
            ops.push(json!({
                "domain": "providers_models",
                "kind": "upsert",
                "id": format!("provider:{id}"),
                "value": row
            }));
        }
    }
    for (id, _) in before {
        if !after.iter().any(|(current, _)| current == &id) {
            ops.push(json!({
                "domain": "providers_models",
                "kind": "remove",
                "id": format!("provider:{id}")
            }));
        }
    }
    let mut fields = Map::new();
    for key in [
        "model_contexts",
        "model_concurrency_default",
        "binding_issues",
        "exists",
        "raw_editor_available",
        "service_account_recheck_seconds",
    ] {
        let old = previous.get(key).unwrap_or(&Value::Null);
        let new = current.get(key).unwrap_or(&Value::Null);
        if old == new {
            continue;
        }
        if key == "model_contexts"
            && let (Some(old), Some(new)) = (old.as_object(), new.as_object())
        {
            let changed: Map<String, Value> = new
                .iter()
                .filter(|(name, value)| old.get(*name) != Some(*value))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            if !changed.is_empty() {
                fields.insert(key.into(), Value::Object(changed));
            }
            continue;
        }
        fields.insert(key.into(), new.clone());
    }
    let changed = !ops.is_empty() || !fields.is_empty();
    (ops, fields, changed)
}

fn patch_event(previous: &Value, current: &Value) -> Result<Option<Value>, ()> {
    if previous == current {
        return Ok(None);
    }
    let base = projection_revision(previous);
    let revision = projection_revision(current);
    if revision < base {
        return Err(());
    }
    let (Some(previous_domains), Some(current_domains)) = (
        previous["domains"].as_object(),
        current["domains"].as_object(),
    ) else {
        return Err(());
    };
    let mut ops = Vec::new();
    let mut changed = Vec::new();
    let mut domain_fields = Map::new();
    for (name, domain) in current_domains {
        let old = previous_domains.get(name).unwrap_or(&Value::Null);
        if old == domain {
            continue;
        }
        if name == "providers_models" && old.is_object() && domain.is_object() {
            let (provider_ops, fields, provider_changed) = provider_patch(old, domain);
            ops.extend(provider_ops);
            if !fields.is_empty() {
                domain_fields.insert(name.clone(), Value::Object(fields));
            }
            if provider_changed {
                changed.push(Value::String(name.clone()));
            }
        } else {
            ops.push(json!({
                "domain": name,
                "kind": "replace",
                "value": domain
            }));
            changed.push(Value::String(name.clone()));
        }
        if ops.len() > 256 {
            return Err(());
        }
    }
    let mut patch = Map::new();
    patch.insert("protocol_version".into(), 1.into());
    patch.insert("event".into(), "patch".into());
    patch.insert("base_revision".into(), base.into());
    patch.insert("revision".into(), revision.into());
    patch.insert("domains".into(), Value::Array(changed));
    patch.insert("ops".into(), Value::Array(ops));
    for key in ["service", "drafts", "disk", "action_summaries"] {
        if previous.get(key) != current.get(key) {
            patch.insert(key.into(), current.get(key).cloned().unwrap_or(Value::Null));
        }
    }
    if !domain_fields.is_empty() {
        patch.insert("domain_fields".into(), Value::Object(domain_fields));
    }
    let has_ops = patch["ops"].as_array().is_some_and(|ops| !ops.is_empty());
    let has_top = [
        "service",
        "drafts",
        "disk",
        "action_summaries",
        "domain_fields",
    ]
    .iter()
    .any(|key| patch.contains_key(*key));
    if !has_ops && !has_top {
        if revision == base {
            return Ok(None);
        }
        return Ok(None);
    }
    Ok(Some(Value::Object(patch)))
}

fn time_bound(value: &Value) -> Result<Option<f64>, Failure> {
    if value.is_null() {
        return Ok(None);
    }
    if value.is_boolean() {
        return Err(("invalid_time_range", "Log time range is invalid"));
    }
    let value = value
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or(("invalid_time_range", "Log time range is invalid"))?;
    Ok(Some(if value > 10_000_000_000.0 {
        value / 1000.0
    } else {
        value
    }))
}
pub fn codex_home(home: &Path) -> PathBuf {
    env_path("CODEX_HOME").unwrap_or_else(|| home.join(".codex"))
}

fn expand_home_path(path: PathBuf) -> PathBuf {
    if path == Path::new("~") {
        return std::env::var_os("HOME").map(PathBuf::from).unwrap_or(path);
    }
    if let Ok(suffix) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
    {
        return home.join(suffix);
    }
    path
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(expand_home_path)
}

fn display_path(path: &Path) -> String {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return path.to_string_lossy().into_owned();
    };
    if path == home {
        return "~".into();
    }
    path.strip_prefix(&home)
        .ok()
        .map(|relative| format!("~/{}", relative.to_string_lossy().replace('\\', "/")))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn regular_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}

fn claude_settings_path(home: &Path) -> PathBuf {
    if let Some(path) = env_path("CLAUDE_SETTINGS_PATH") {
        return path;
    }
    if let Some(root) = env_path("CLAUDE_CONFIG_DIR") {
        return if root
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("json"))
        {
            root
        } else {
            root.join("settings.json")
        };
    }
    home.join(".claude/settings.json")
}

fn pi_config_dir(home: &Path) -> PathBuf {
    env_path("PI_CODING_AGENT_DIR").unwrap_or_else(|| home.join(".pi/agent"))
}

fn dsh_home(home: &Path) -> PathBuf {
    env_path("DSH_HOME").unwrap_or_else(|| home.join(".dsh"))
}

fn opencode_config_dir(home: &Path) -> PathBuf {
    if let Some(path) = env_path("OPENCODE_CONFIG_DIR") {
        return path;
    }
    let root = if cfg!(target_os = "windows") {
        env_path("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"))
    } else {
        env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
    };
    root.join("opencode")
}

fn opencode_data_dir(home: &Path) -> PathBuf {
    if let Some(path) = env_path("OPENCODE_DATA_DIR") {
        return path;
    }
    let root = if cfg!(target_os = "windows") {
        env_path("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local"))
    } else {
        env_path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"))
    };
    root.join("opencode")
}

fn first_existing(candidates: [PathBuf; 2]) -> PathBuf {
    candidates
        .iter()
        .find(|path| regular_file(path))
        .cloned()
        .unwrap_or_else(|| candidates[0].clone())
}

pub fn files(home: &Path) -> Vec<Value> {
    let codex_home = codex_home(home);
    let mut output = vec![
        ("config", "config.toml", "toml"),
        ("auth", "auth.json", "json"),
    ]
    .into_iter()
    .map(|(doc, rel, language)| {
        let path = codex_home.join(rel);
        json!({
            "id": format!("codex.{doc}"),
            "client": "codex",
            "domain": "codex",
            "document": doc,
            "name": path.file_name().unwrap().to_string_lossy(),
            "path": path,
            "display_path": display_path(&path),
            "language": language,
            "exists": path.symlink_metadata().is_ok_and(|meta| meta.is_file())
        })
    })
    .collect::<Vec<_>>();
    let claude = claude_settings_path(home);
    output.push(json!({
        "id": "claude.settings",
        "client": "claude",
        "app": "claudeCode",
        "domain": "claude",
        "document": "settings",
        "name": claude.file_name().unwrap_or_default().to_string_lossy(),
        "path": claude,
        "display_path": display_path(&claude),
        "language": "json",
        "exists": regular_file(&claude)
    }));
    claude_desktop_files(&mut output, home);

    let antigravity = home.join(".gemini/config/config.json");
    output.push(json!({
        "id": "antigravity.config",
        "client": "antigravity",
        "domain": "antigravity",
        "document": "config",
        "name": "config.json",
        "path": antigravity,
        "display_path": display_path(&antigravity),
        "language": "json",
        "exists": regular_file(&antigravity)
    }));
    let custom_models = home.join(".gemini/antigravity/custom_models.json");
    output.push(json!({
        "id": "antigravity.custom_models",
        "client": "antigravity",
        "domain": "antigravity",
        "document": "custom_models",
        "name": "custom_models.json",
        "path": custom_models,
        "display_path": display_path(&custom_models),
        "language": "json",
        "exists": regular_file(&custom_models)
    }));

    let pi = pi_config_dir(home);
    let dsh = dsh_home(home);
    let opencode_config = opencode_config_dir(home);
    let opencode_data = opencode_data_dir(home);
    let client_paths = [
        ("pi", "pi_settings", pi.join("settings.json"), "json"),
        ("pi", "pi_models", pi.join("models.json"), "json"),
        ("pi", "pi_auth", pi.join("auth.json"), "json"),
        ("dsh", "dsh_settings", dsh.join("settings.yaml"), "yaml"),
        (
            "dsh",
            "dsh_desktop_settings",
            dsh.join("profiles/desktop/cordis.patch.yml"),
            "yaml",
        ),
        (
            "opencode",
            "opencode_config",
            first_existing([
                opencode_config.join("opencode.json"),
                opencode_config.join("opencode.jsonc"),
            ]),
            "json",
        ),
        (
            "opencode",
            "opencode_auth",
            opencode_data.join("auth.json"),
            "json",
        ),
    ];
    output.extend(
        client_paths
            .into_iter()
            .map(|(client, doc, path, language)| {
                json!({
                    "id": doc,
                    "client": client,
                    "domain": "clients",
                    "document": doc,
                    "name": path.file_name().unwrap_or_default().to_string_lossy(),
                    "path": path,
                    "display_path": display_path(&path),
                    "language": language,
                    "exists": regular_file(&path)
                })
            }),
    );
    let agents = codex_home.join("AGENTS.md");
    output.push(json!({
        "id": "codex_agents",
        "client": "codex",
        "domain": "clients",
        "document": "codex_agents",
        "name": "AGENTS.md",
        "path": agents,
        "display_path": display_path(&agents),
        "language": "text",
        "exists": regular_file(&agents)
    }));
    output
}

pub fn visible_files(home: &Path) -> Vec<Value> {
    files(home)
        .into_iter()
        .filter(|row| {
            !(row["domain"] == "antigravity"
                && row["document"] == "custom_models"
                && row["exists"] != true)
        })
        .collect()
}

fn claude_desktop_files(output: &mut Vec<Value>, home: &Path) {
    let library = env_path("CLAUDE_DESKTOP_CONFIG_LIBRARY").unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Claude-3p/configLibrary")
        } else if cfg!(target_os = "windows") {
            env_path("LOCALAPPDATA")
                .unwrap_or_else(|| home.join("AppData/Local"))
                .join("Claude-3p/configLibrary")
        } else {
            env_path("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("Claude-3p/configLibrary")
        }
    });
    let metadata_path = library.join("_meta.json");
    let applied_id = std::fs::symlink_metadata(&metadata_path)
        .ok()
        .filter(|meta| meta.is_file() && meta.len() <= 64 * 1024)
        .and_then(|_| std::fs::read(&metadata_path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| {
            value
                .get("appliedId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|id| {
            id.len() <= 128
                && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        });
    let desktop = applied_id
        .as_ref()
        .map(|id| library.join(format!("{id}.json")));
    let desktop_path = desktop.as_ref().unwrap_or(&library);
    let desktop_name = desktop.as_ref().map_or_else(
        || "configLibrary".into(),
        |path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        },
    );
    output.push(json!({
        "id":"claude.desktop",
        "client":"claude",
        "app":"claudeDesktop",
        "domain":"claude",
        "document":"desktop",
        "name":desktop_name,
        "path":desktop_path,
        "display_path":display_path(desktop_path),
        "language":"json",
        "exists":regular_file(desktop_path)
    }));
    let developer = env_path("CLAUDE_DESKTOP_DEVELOPER_SETTINGS").unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Claude/developer_settings.json")
        } else if cfg!(target_os = "windows") {
            env_path("APPDATA")
                .unwrap_or_else(|| home.join("AppData/Roaming"))
                .join("Claude/developer_settings.json")
        } else {
            env_path("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("Claude/developer_settings.json")
        }
    });
    output.push(json!({
        "id":"claude.developer",
        "client":"claude",
        "app":"claudeDesktop",
        "domain":"claude",
        "document":"developer",
        "name":developer.file_name().unwrap_or_default().to_string_lossy(),
        "path":developer,
        "display_path":display_path(&developer),
        "language":"json",
        "exists":regular_file(&developer)
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn append_request(path: &Path, value: Value) {
        crate::runtime_store::append_record(
            path,
            &value.to_string(),
            crate::runtime_store::DEFAULT_RECORD_RETENTION,
        )
        .unwrap();
    }

    fn dispatch(
        activity: &Activity,
        session: &LogSession,
        operation: &str,
        payload: Value,
    ) -> Result<Value, Failure> {
        activity.dispatch(
            session,
            &json!({"type": format!("logs.{operation}"), "payload": payload}),
        )
    }

    #[tokio::test]
    async fn job_subscription_unpolled_flood_retires_and_reports_gone() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let subscription = activity
            .subscribe("owner", &json!({"topics":["job"]}))
            .unwrap();
        let id = subscription["subscription_id"].as_str().unwrap();
        let queue = activity.subscriptions.lock().unwrap()[id].queue.clone();
        for revision in 0..(JOB_QUEUE_LIMIT * 4) as u64 {
            activity.publish_job(
                revision,
                format!("job-{revision}"),
                "done",
                Some(json!({"detail":"x".repeat(4096)})),
            );
        }
        assert!(
            !activity.subscriptions.lock().unwrap().contains_key(id),
            "an unpolled job flood must retire the subscription"
        );
        assert!(queue.lock().unwrap().jobs.is_empty());
        assert!(activity.poll("owner", id, 0.0).await.is_none());
    }

    #[tokio::test]
    async fn job_subscription_byte_budget_retires_instead_of_dropping_results() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let subscription = activity
            .subscribe("owner", &json!({"topics":["job", "resync"]}))
            .unwrap();
        let id = subscription["subscription_id"].as_str().unwrap();
        let queue = activity.subscriptions.lock().unwrap()[id].queue.clone();
        let result = json!({"detail":"x".repeat(JOB_QUEUE_BYTES / 2)});
        activity.publish_job(7, "first".into(), "done", Some(result.clone()));
        assert_eq!(queue.lock().unwrap().jobs.len(), 1);
        activity.publish_job(7, "second".into(), "done", Some(result));
        assert!(activity.poll("owner", id, 0.0).await.is_none());
        let queue = queue.lock().unwrap();
        assert!(queue.retired && queue.jobs.is_empty());
        assert_eq!(queue.job_bytes, 0);
        assert!(!queue.needs_resync);
    }

    #[tokio::test]
    async fn job_subscription_poll_releases_byte_budget_and_preserves_large_results() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let subscription = activity
            .subscribe("owner", &json!({"topics":["job"]}))
            .unwrap();
        let id = subscription["subscription_id"].as_str().unwrap();
        let queue = activity.subscriptions.lock().unwrap()[id].queue.clone();
        let result = json!({"detail":"x".repeat(JOB_QUEUE_BYTES / 2)});
        for revision in 0..4 {
            activity.publish_job(revision, "large".into(), "done", Some(result.clone()));
            let delivered = activity.poll("owner", id, 0.0).await.unwrap().unwrap();
            assert_eq!(delivered.revision, revision);
            assert_eq!(delivered.result.as_ref(), Some(&result));
            assert_eq!(queue.lock().unwrap().job_bytes, 0);
        }
        assert!(activity.poll("owner", id, 0.0).await.unwrap().is_none());
        activity.publish_job(
            4,
            "oversized".into(),
            "done",
            Some(json!({"detail":"x".repeat(JOB_QUEUE_BYTES)})),
        );
        assert!(activity.poll("owner", id, 0.0).await.is_none());
    }

    #[tokio::test]
    async fn job_subscription_preserves_terminal_results_at_the_event_limit() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let owner = activity
            .subscribe("owner", &json!({"topics":["job"]}))
            .unwrap();
        let other = activity
            .subscribe("other", &json!({"topics":["job"]}))
            .unwrap();
        let owner_id = owner["subscription_id"].as_str().unwrap();
        let other_id = other["subscription_id"].as_str().unwrap();
        for job in 0..JOB_QUEUE_LIMIT / 2 {
            activity.publish_job(job as u64, format!("job-{job}"), "running", None);
            activity.publish_job(
                job as u64,
                format!("job-{job}"),
                if job % 2 == 0 { "done" } else { "failed" },
                Some(json!({"answer":job,"detail":"terminal result"})),
            );
        }
        let owner_queue = activity.subscriptions.lock().unwrap()[owner_id]
            .queue
            .clone();
        let other_queue = activity.subscriptions.lock().unwrap()[other_id]
            .queue
            .clone();
        assert!(Arc::ptr_eq(
            &owner_queue.lock().unwrap().jobs[1].event,
            &other_queue.lock().unwrap().jobs[1].event,
        ));
        assert!(activity.poll("other", owner_id, 0.0).await.is_none());
        for (session, id) in [("owner", owner_id), ("other", other_id)] {
            for job in 0..JOB_QUEUE_LIMIT / 2 {
                let running = activity.poll(session, id, 0.0).await.unwrap().unwrap();
                assert_eq!(running.kind, "job");
                assert_eq!(running.job_id, Some(format!("job-{job}")));
                assert_eq!(running.state.as_deref(), Some("running"));
                assert!(running.result.is_none());
                let terminal = activity.poll(session, id, 0.0).await.unwrap().unwrap();
                assert_eq!(terminal.revision, job as u64);
                assert_eq!(terminal.job_id, running.job_id);
                assert_eq!(
                    terminal.state.as_deref(),
                    Some(if job % 2 == 0 { "done" } else { "failed" })
                );
                assert_eq!(
                    terminal.result,
                    Some(json!({"answer":job,"detail":"terminal result"}))
                );
            }
            assert!(activity.poll(session, id, 0.0).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn job_subscription_late_poll_expires_instead_of_reviving_retained_results() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let subscription = activity
            .subscribe("owner", &json!({"topics":["job"]}))
            .unwrap();
        let id = subscription["subscription_id"].as_str().unwrap();
        let queue = activity.subscriptions.lock().unwrap()[id].queue.clone();
        activity.publish_job(7, "job".into(), "done", Some(json!({"answer":42})));
        queue.lock().unwrap().last_poll = std::time::Instant::now() - SUBSCRIPTION_IDLE_TIMEOUT;
        assert!(activity.poll("owner", id, 0.0).await.is_none());
        assert!(!activity.subscriptions.lock().unwrap().contains_key(id));
        let queue = queue.lock().unwrap();
        assert!(queue.retired && queue.jobs.is_empty());
        assert_eq!(queue.job_bytes, 0);
    }

    #[tokio::test]
    async fn job_subscription_idle_expiry_runs_even_for_unrelated_publish_topics() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let subscription = activity
            .subscribe("owner", &json!({"topics":["job"]}))
            .unwrap();
        let id = subscription["subscription_id"].as_str().unwrap();
        let sub = activity.subscriptions.lock().unwrap()[id].clone();
        activity.publish_job(7, "job".into(), "done", Some(json!({"answer":42})));
        let notified = sub.wakeup.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        sub.queue.lock().unwrap().last_poll = std::time::Instant::now() - SUBSCRIPTION_IDLE_TIMEOUT;
        activity.publish(8, "runtime.settings");
        assert!(futures_util::poll!(notified).is_ready());
        assert!(activity.poll("owner", id, 0.0).await.is_none());
        assert!(sub.queue.lock().unwrap().jobs.is_empty());
    }

    #[test]
    fn job_subscription_creation_reclaims_idle_slots_at_the_subscriber_cap() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let subscription = activity.subscribe("owner", &json!({})).unwrap();
        let id = subscription["subscription_id"].as_str().unwrap();
        let sub = activity.subscriptions.lock().unwrap()[id].clone();
        {
            let mut subscriptions = activity.subscriptions.lock().unwrap();
            for index in 1..1024 {
                subscriptions.insert(format!("idle-{index}"), sub.clone());
            }
        }
        assert!(activity.subscribe("new-owner", &json!({})).is_err());
        sub.queue.lock().unwrap().last_poll = std::time::Instant::now() - SUBSCRIPTION_IDLE_TIMEOUT;
        assert!(activity.subscribe("new-owner", &json!({})).is_ok());
        assert_eq!(activity.subscriptions.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn job_subscription_removal_retires_in_flight_polls_without_affecting_other_owners() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let owner = activity.subscribe("owner", &json!({})).unwrap();
        let other = activity.subscribe("other", &json!({})).unwrap();
        let owner_id = owner["subscription_id"].as_str().unwrap();
        let other_id = other["subscription_id"].as_str().unwrap();
        let pending = activity.poll("owner", owner_id, 25.0);
        tokio::pin!(pending);
        assert!(futures_util::poll!(pending.as_mut()).is_pending());
        activity.remove("owner");
        assert!(matches!(
            futures_util::poll!(pending),
            std::task::Poll::Ready(None)
        ));
        activity.publish_job(7, "job".into(), "done", Some(json!({"answer":42})));
        let event = activity
            .poll("other", other_id, 0.0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.result, Some(json!({"answer":42})));
    }

    #[tokio::test]
    async fn job_subscription_snapshot_resync_and_topic_filtering_are_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let all = activity.subscribe("owner", &json!({})).unwrap();
        let snapshots = activity
            .subscribe("viewer", &json!({"topics":["snapshot", "resync"]}))
            .unwrap();
        let all_id = all["subscription_id"].as_str().unwrap();
        let snapshots_id = snapshots["subscription_id"].as_str().unwrap();
        activity.publish(7, "runtime.settings");
        for (owner, id) in [("owner", all_id), ("viewer", snapshots_id)] {
            let event = activity.poll(owner, id, 0.0).await.unwrap().unwrap();
            assert_eq!(event.kind, "snapshot");
            assert_eq!(event.revision, 7);
        }
        activity.publish(8, "runtime.settings");
        assert_eq!(
            activity
                .poll("owner", all_id, 0.0)
                .await
                .unwrap()
                .unwrap()
                .kind,
            "state"
        );
        activity
            .poll("viewer", snapshots_id, 0.0)
            .await
            .unwrap()
            .unwrap();
        for revision in 9..50 {
            activity.publish(revision, "runtime.settings");
        }
        let queue = activity.subscriptions.lock().unwrap()[all_id].queue.clone();
        assert_eq!(queue.lock().unwrap().events.len(), 32);
        activity.publish_job(50, "terminal".into(), "done", Some(json!({"answer":42})));
        let job = activity.poll("owner", all_id, 0.0).await.unwrap().unwrap();
        assert_eq!(job.kind, "job");
        assert_eq!(job.result, Some(json!({"answer":42})));
        for (owner, id) in [("owner", all_id), ("viewer", snapshots_id)] {
            let resync = activity.poll(owner, id, 0.0).await.unwrap().unwrap();
            assert_eq!(resync.kind, "resync");
            assert_eq!(resync.revision, 49);
            assert!(activity.poll(owner, id, 0.0).await.unwrap().is_none());
        }
        activity.publish(51, "runtime.settings");
        let event = activity.poll("owner", all_id, 0.0).await.unwrap().unwrap();
        assert_eq!(event.kind, "state");
        assert_eq!(event.revision, 51);
    }

    #[test]
    fn publish_does_not_write_actions_and_menu_actions_are_validated_and_persisted() {
        let root = tempfile::tempdir().unwrap();
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        activity.publish(7, "runtime.settings");
        assert_eq!(
            activity.view(&session, &json!({"tab":"actions"})).unwrap()["log"]["line_count"],
            0
        );
        assert_eq!(activity.summary(&session)["actions"]["line_count"], 0);

        dispatch(
            &activity,
            &session,
            "record_menu_action",
            json!({"tab":"actions","menu_action":"open-logs"}),
        )
        .unwrap();
        let view = activity.view(&session, &json!({"tab":"actions"})).unwrap();
        assert_eq!(view["log"]["line_count"], 1);
        let line = view["log"]["records"][0].as_str().unwrap();
        assert!(line.ends_with("[INFO] open-logs"), "{line}");
        assert!(root.path().join("actions.log").is_file());
        assert!(!root.path().join("activity-log.jsonl").exists());

        for invalid in ["webdav-toggle", "not-a-menu-action"] {
            let error = dispatch(
                &activity,
                &session,
                "record_menu_action",
                json!({"tab":"actions","menu_action":invalid}),
            )
            .unwrap_err();
            assert_eq!(error.1, "Menu action is invalid");
        }
    }

    #[test]
    fn service_log_cleans_noise_repeats_merged_records_and_tracebacks() {
        let root = tempfile::tempdir().unwrap();
        let lines = [
            "[2026-08-01T04:10:11Z] #----------------------#",
            "[2026-08-01T04:10:11Z] # Give Feedback / Get Help: https://github.com/BerriAI/litellm/issues/new #",
            "[2026-08-01T04:10:11Z] openai/example-model",
            "[2026-08-01T04:10:11Z]    ██╗     ██╗████████╗███████╗",
            "[2026-08-01T04:10:11Z] LiteLLM: Proxy initialized with Config, Set models:",
            "[2026-08-01T04:10:11Z] gemini-3.1-pro",
            "[2026-08-01T04:10:11Z] INFO: Started server process [101]",
            "[2026-08-01T04:10:11Z] INFO: Waiting for application startup.",
            "[2026-08-01T04:10:11Z] INFO: Started server process [102]",
            "[2026-08-01T04:10:11Z] INFO: Waiting for application startup.",
            "[2026-08-01T04:10:12Z] INFO: 127.0.0.1:50001 - \"GET /v1/models HTTP/1.1\" 200 OK",
            "[2026-08-01T04:10:12Z] INFO: 127.0.0.1:50002 - \"GET /v1/models HTTP/1.1\" 200 OK",
            "[2026-08-01T04:10:12Z] INFO: Traceback (most recent call last):",
            "[2026-08-01T04:10:12Z] INFO: File \"worker.py\", line 7, in run",
            "[2026-08-01T04:10:12Z] INFO: response = await self._send()",
            "[2026-08-01T04:10:12Z] INFO: ValueError: upstream failed",
            "[2026-08-01T04:10:12Z] INFO: after traceback",
            "[2026-08-01T04:10:11Z]    gemini-3.1-pro[2026-08-01T04:10:11Z] INFO: Started server process [101]",
        ];
        fs::write(root.path().join("server.log"), lines.join("\n") + "\n").unwrap();
        let records = Activity::new(root.path())
            .view(&LogSession::default(), &json!({"tab":"service"}))
            .unwrap()["log"]["records"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(records.len(), 5, "{records:?}");
        assert_eq!(
            records[0],
            "[2026-08-01T04:10:11Z] INFO: Started server process [101] (×3)"
        );
        assert_eq!(
            records[1],
            "[2026-08-01T04:10:11Z] INFO: Waiting for application startup. (×2)"
        );
        assert_eq!(
            records[2],
            "[2026-08-01T04:10:12Z] INFO: 127.0.0.1:50001 - \"GET <private-path> HTTP/1.1\" 200 OK (×2)"
        );
        assert!(records[3].as_str().unwrap().contains("File \"worker.py\""));
        assert!(
            records[3]
                .as_str()
                .unwrap()
                .contains("ValueError: upstream failed")
        );
        assert_eq!(records[4], "[2026-08-01T04:10:12Z] INFO: after traceback");
    }

    #[test]
    fn route_trace_reads_previous_segment_clears_and_tails_appends() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("runtime-settings.env"),
            "YOUNG_ROUTER_LOG_VIEW_LIMIT=2\n",
        )
        .unwrap();
        let older = json!({"timestamp":"2026-08-01T04:10:11Z","event":"selected_deployment","model_group":"older-chat"});
        let newer = json!({"timestamp":"2026-08-01T04:10:12Z","event":"selected_deployment","model_group":"newer-chat"});
        fs::write(
            root.path().join("server.log.1"),
            format!("litellm_route_trace {older}\nordinary\n"),
        )
        .unwrap();
        fs::write(
            root.path().join("server.log"),
            format!("litellm_route_trace {newer}\n"),
        )
        .unwrap();
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        let tab = activity
            .view(&LogSession::default(), &json!({"tab":"route-trace"}))
            .unwrap();
        assert_eq!(tab["log"]["line_count"], 2);
        assert_eq!(tab["log"]["records"][0]["public_model"], "older-chat");
        assert_eq!(tab["log"]["records"][1]["public_model"], "newer-chat");

        dispatch(&activity, &session, "clear", json!({"tab":"route-trace"})).unwrap();
        assert_eq!(
            activity
                .view(&session, &json!({"tab":"route-trace"}))
                .unwrap()["log"]["line_count"],
            0
        );
        let after = json!({"timestamp":"2026-08-01T04:10:13Z","event":"selected_deployment","model_group":"after-chat"});
        let complete = format!("litellm_route_trace {after}\n");
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(root.path().join("server.log"))
            .unwrap();
        use std::io::Write as _;
        file.write_all(complete[..20].as_bytes()).unwrap();
        assert_eq!(
            activity
                .view(&session, &json!({"tab":"route-trace"}))
                .unwrap()["log"]["line_count"],
            0
        );
        file.write_all(complete[20..].as_bytes()).unwrap();
        let records = activity
            .view(&session, &json!({"tab":"route-trace"}))
            .unwrap()["log"]["records"]
            .clone();
        assert_eq!(records.as_array().unwrap().len(), 1);
        assert_eq!(records[0]["public_model"], "after-chat");
    }

    #[test]
    fn route_trace_projects_nested_details_failed_routes_and_redacts_paths() {
        let root = tempfile::tempdir().unwrap();
        let secret = "sk-synthetic-view-secret";
        let payload = json!({
            "timestamp":"2026-08-01T04:10:11Z",
            "event":"selected_deployment",
            "request_id":"request-a",
            "session_id":"session-a",
            "model_group":"public-chat",
            "route_key": format!("model=public-chat / provider=provider-a / upstream=openai/upstream-chat / key={secret}"),
            "deployment": {"id":"deployment-a","provider":"provider-a","model":"openai/upstream-chat","order":0.08,"surface":"openai/responses","upstream_protocol_mode":"fallback","upstream_url_surface":"openai/chat"},
            "request": {"preview":"private request body","interface":{"effective_upstream_surface":"responses","stream":true}},
            "failed_route_key":"model=public-chat / provider=provider-b / upstream=openai/two",
            "failed_deployment_id":"deployment-b",
            "candidates":[{"id":"deployment-c","provider":"provider-c","model":"openai/three","order":3}]
        });
        fs::write(
            root.path().join("server.log"),
            format!("[2026-08-01T04:10:11Z] litellm_route_trace {payload}\n"),
        )
        .unwrap();
        let view = Activity::new(root.path())
            .view(&LogSession::default(), &json!({"tab":"route-trace"}))
            .unwrap();
        let record = &view["log"]["records"][0];
        assert_eq!(record["public_model"], "public-chat");
        assert_eq!(record["upstream_model"], "upstream-chat");
        assert_eq!(record["provider"], "provider-a");
        assert_eq!(
            record["detail"],
            "order=0.08 · protocol=responses · stream=true"
        );
        assert_eq!(record["route"]["deployment_id"], "deployment-a");
        assert_eq!(record["route"]["surface"], "openai/responses");
        assert_eq!(record["failed_route"]["deployment_id"], "deployment-b");
        assert_eq!(
            record["candidate_routes"][0]["deployment_id"],
            "deployment-c"
        );
        assert!(!view.to_string().contains(secret));
        assert!(!view.to_string().contains("private request body"));
    }

    #[test]
    fn requests_page_load_older_clear_mode_filter_and_paging() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("recent-requests.jsonl");
        for index in 0..1200 {
            append_request(
                &path,
                json!({
                    "ts": format!("2026-08-01T{:02}:{:02}:{:02}Z", index / 3600, index / 60 % 60, index % 60),
                    "request_id": format!("row-{index}"),
                    "status": "success",
                    "stream": index % 2 == 0
                }),
            );
        }
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        let first = activity
            .view(&LogSession::default(), &json!({"tab":"requests"}))
            .unwrap();
        assert_eq!(first["log"]["line_count"], 300);
        assert_eq!(first["log"]["page_rows"], 300);
        assert_eq!(first["log"]["has_older"], true);
        assert_eq!(first["log"]["records"][0]["request_id"], "row-900");
        dispatch(&activity, &session, "load_older", json!({"tab":"requests"})).unwrap();
        let second = activity.view(&session, &json!({"tab":"requests"})).unwrap();
        assert_eq!(second["log"]["line_count"], 600);
        assert_eq!(second["log"]["page_rows"], 600);
        assert_eq!(second["log"]["records"][0]["request_id"], "row-600");

        dispatch(
            &activity,
            &session,
            "set_filter",
            json!({"tab":"requests","filter":"流式"}),
        )
        .unwrap();
        let streaming = activity.view(&session, &json!({"tab":"requests"})).unwrap();
        assert!(
            streaming["log"]["records"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["stream"] == true)
        );
        dispatch(
            &activity,
            &session,
            "set_filter",
            json!({"tab":"requests","filter":""}),
        )
        .unwrap();

        dispatch(&activity, &session, "clear", json!({"tab":"requests"})).unwrap();
        assert_eq!(
            activity.view(&session, &json!({"tab":"requests"})).unwrap()["log"]["line_count"],
            0
        );
        append_request(
            &path,
            json!({"ts":"2026-08-01T23:59:59Z","request_id":"newest","status":"success"}),
        );
        let after = activity.view(&session, &json!({"tab":"requests"})).unwrap();
        assert_eq!(after["log"]["line_count"], 1);
        assert_eq!(after["log"]["records"][0]["request_id"], "newest");
        assert_eq!(after["log"]["page_rows"], 300);
    }

    #[test]
    fn requests_filter_uses_the_supplied_time_zone() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("recent-requests.jsonl");
        append_request(
            &path,
            json!({
                "time": "2026-08-01T11:59:00Z",
                "request_id": "row-719",
                "status": "success"
            }),
        );
        append_request(
            &path,
            json!({
                "time": "2026-08-01T19:59:00Z",
                "request_id": "row-1199",
                "status": "success"
            }),
        );
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        dispatch(
            &activity,
            &session,
            "set_filter",
            json!({
                "tab": "requests",
                "filter": "19:59:00"
            }),
        )
        .unwrap();
        let view = activity
            .view(
                &session,
                &json!({"tab":"requests", "time_zone":"Asia/Shanghai"}),
            )
            .unwrap();
        assert_eq!(view["log"]["records"].as_array().unwrap().len(), 1);
        assert_eq!(view["log"]["records"][0]["request_id"], "row-719");
    }

    #[test]
    fn request_lifecycle_collapses_stale_hedges_and_late_callbacks() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("recent-requests.jsonl");
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let stale = (chrono::Utc::now() - chrono::Duration::hours(7))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        for row in [
            json!({"ts":now,"request_id":"done","deployment_id":"a","status":"pending"}),
            json!({"ts":now,"request_id":"done","deployment_id":"a","status":"success"}),
            json!({"ts":now,"request_id":"late","deployment_id":"b","status":"stuck","error":{"reason":"timeout"}}),
            json!({"ts":now,"request_id":"late","deployment_id":"b","status":"success"}),
            json!({"ts":stale,"request_id":"abandoned","status":"pending"}),
            json!({"ts":now,"request_id":"primary","deployment_id":"p","status":"stream"}),
            json!({"ts":now,"request_id":"hedge","deployment_id":"h","status":"pending","hedge_parent":{"request_id":"primary","deployment_id":"p"}}),
        ] {
            append_request(&path, row);
        }
        let records = Activity::new(root.path())
            .view(&LogSession::default(), &json!({"tab":"requests"}))
            .unwrap()["log"]["records"]
            .as_array()
            .unwrap()
            .clone();
        let by_id: HashMap<_, _> = records
            .iter()
            .map(|row| (row["request_id"].as_str().unwrap(), row))
            .collect();
        assert_eq!(records.len(), 5);
        assert_eq!(by_id["done"]["status"], "success");
        assert_eq!(by_id["late"]["status"], "stuck");
        assert_eq!(by_id["late"]["late_callback"]["status"], "success");
        assert_eq!(by_id["abandoned"]["status"], "aborted");
        assert_eq!(by_id["abandoned"]["aborted"]["reason"], "stale");
        assert_eq!(by_id["primary"]["hedge_target"], true);
        assert_eq!(by_id["primary"]["parallel_attempt_active"], true);
        assert_eq!(by_id["hedge"]["parallel_attempt_active"], true);
    }

    #[test]
    fn request_projection_resolves_config_usage_errors_and_redacts() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("config.yaml"),
            r#"providers:
  provider-a:
    api_base: https://provider-a.example/v1
    api_keys:
      - name: key-a
        value: key-a
model_list:
  - model_name: public-chat
    litellm_params:
      model: openai/upstream-chat
      api_key: key-a
    model_info:
      id: abcdef12
      order: 0.08
"#,
        )
        .unwrap();
        let path = root.path().join("recent-requests.jsonl");
        append_request(
            &path,
            json!({
                "ts":"2026-08-01T04:10:00Z",
                "request_id":"dynamic",
                "status":"failure",
                "deployment_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "provider":"provider-a",
                "upstream_model":"openai/upstream-chat",
                "api_key_name":"key-a",
                "route_key":"model=openai/upstream-chat / provider=provider-a / upstream=openai/upstream-chat / key=key-a / order=1",
                "usage":{"prompt_tokens":20000,"completion_tokens":120,"cache_read_tokens":18000},
                "error":{"status_code":403,"type":"AuthenticationError","reason":"failed at /Users/someone/private sk-synthetic-secret","message":"private upstream body"}
            }),
        );
        let record = &Activity::new(root.path())
            .view(&LogSession::default(), &json!({"tab":"requests"}))
            .unwrap()["log"]["records"][0];
        assert_eq!(record["public_model"], "public-chat");
        assert_eq!(record["usage"]["input_tokens"], 20000);
        assert_eq!(record["usage"]["cache_read_tokens"], 18000);
        assert_eq!(record["error"]["status_code"], 403);
        assert!(
            record["error"]["reason"]
                .as_str()
                .unwrap()
                .contains("<private-path>")
        );
        assert!(!record.to_string().contains("synthetic-secret"));
        assert!(!record.to_string().contains("private upstream body"));
    }

    #[test]
    fn recovery_projects_live_states_cooldowns_and_clears_both_documents() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        let now = chrono::Utc::now();
        fs::write(
            runtime.join("route-recovery-state.json"),
            json!({"recoveries":{
                "live":{"heartbeat_at":(now-chrono::Duration::seconds(5)).to_rfc3339(),"status":"polling","model_group":"public-chat","attempt":2,"attempt_timeout_seconds":120,"diagnostic":{"kind":"timeout"}},
                "stale":{"heartbeat_at":(now-chrono::Duration::minutes(5)).to_rfc3339(),"status":"polling","model_group":"stale-chat"}
            }})
            .to_string(),
        )
        .unwrap();
        fs::write(
            runtime.join("deployment-cooldowns.json"),
            json!({
                "schema_version":1,
                "cooldowns":{"active":{"last_failure_at":now.timestamp()-3,"cooldown_until":now.timestamp()+60,"failures":2,"route_key":"model=public-chat / provider=provider-a / upstream=openai/upstream-chat / key=key-a"}},
                "image_tool_unsupported":{"preserved":{"expires_at":now.timestamp()+60}}
            })
            .to_string(),
        )
        .unwrap();
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        let tab = activity
            .view(&LogSession::default(), &json!({"tab":"recovery"}))
            .unwrap();
        assert_eq!(tab["log"]["line_count"], 2);
        let rendered = tab["log"]["records"].to_string();
        let cooldown = rendered
            .split("cooldown=")
            .nth(1)
            .and_then(|value| value.split('s').next())
            .and_then(|value| value.parse::<i64>().ok())
            .expect("recovery row must name its remaining cooldown");
        assert!((1..=60).contains(&cooldown), "{rendered}");
        assert!(rendered.contains("failures=2"));
        assert!(!tab.to_string().contains("stale-chat"));

        dispatch(
            &activity,
            &session,
            "clear_recovery_and_cooldowns",
            json!({"tab":"recovery"}),
        )
        .unwrap();
        assert_eq!(
            activity.view(&session, &json!({"tab":"recovery"})).unwrap()["log"]["line_count"],
            0
        );
        let recovery =
            crate::runtime_store::read_document(&runtime.join("route-recovery-state.json"))
                .unwrap();
        let cooldown =
            crate::runtime_store::read_document(&runtime.join("deployment-cooldowns.json"))
                .unwrap();
        assert_eq!(recovery["recoveries"], json!({}));
        assert_eq!(cooldown["cooldowns"], json!({}));
        assert_eq!(
            cooldown["image_tool_unsupported"]["preserved"]["expires_at"],
            json!(now.timestamp() + 60)
        );
    }

    #[test]
    fn actions_pause_clear_resume_filter_and_revisions_follow_file_sources() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("actions.log"),
            "first action\nsecond action\n",
        )
        .unwrap();
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        let first = activity
            .view(&LogSession::default(), &json!({"tab":"actions"}))
            .unwrap();
        let revision = first["revision"].clone();
        let unchanged = activity
            .view(&session, &json!({"tab":"actions","revision":revision}))
            .unwrap();
        assert_eq!(unchanged["changed"], false);
        assert_eq!(unchanged["log"], Value::Null);

        dispatch(
            &activity,
            &session,
            "set_filter",
            json!({"tab":"actions","filter":"second"}),
        )
        .unwrap();
        assert_eq!(
            activity.view(&session, &json!({"tab":"actions"})).unwrap()["log"]["line_count"],
            1
        );
        dispatch(&activity, &session, "pause", json!({"tab":"actions"})).unwrap();
        let paused = activity.view(&session, &json!({"tab":"actions"})).unwrap();
        assert_eq!(paused["log"]["paused"], true);
        dispatch(&activity, &session, "clear", json!({"tab":"actions"})).unwrap();
        assert_eq!(
            activity.view(&session, &json!({"tab":"actions"})).unwrap()["log"]["line_count"],
            0
        );
        dispatch(&activity, &session, "resume", json!({"tab":"actions"})).unwrap();
        assert_eq!(
            activity.view(&session, &json!({"tab":"actions"})).unwrap()["log"]["line_count"],
            1
        );
    }

    #[test]
    fn runtime_settings_change_limit_stale_window_and_menu_log_rotation() {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join("runtime-settings.env");
        fs::write(&settings, "YOUNG_ROUTER_LOG_VIEW_LIMIT=100\n").unwrap();
        fs::write(
            root.path().join("actions.log"),
            (0..150)
                .map(|index| format!("line-{index}"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        let view = activity
            .view(&LogSession::default(), &json!({"tab":"actions"}))
            .unwrap();
        assert_eq!(view["log"]["limit"], 100);
        assert_eq!(view["log"]["line_count"], 100);

        let action_log = root.path().join("actions.log");
        fs::write(&action_log, vec![b'x'; 300 * 1024]).unwrap();
        fs::write(
            &settings,
            "YOUNG_ROUTER_LOG_MAX_BYTES=262144\nYOUNG_ROUTER_LOG_BACKUP_SEGMENTS=1\n",
        )
        .unwrap();
        dispatch(
            &activity,
            &session,
            "record_menu_action",
            json!({"tab":"actions","menu_action":"open-logs"}),
        )
        .unwrap();
        assert!(root.path().join("actions.log.1").exists());
        assert!(!root.path().join("actions.log.2").exists());
        assert!(fs::metadata(&action_log).unwrap().len() <= 262_144);
        assert!(
            fs::read_to_string(&action_log)
                .unwrap()
                .contains("open-logs")
        );
    }

    #[test]
    fn request_tab_records_are_store_rows_and_clear_reveals_only_new_requests() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("recent-requests.jsonl");
        append_request(
            &path,
            json!({"ts":"2026-08-01T04:10:00Z","request_id":"first","status":"success"}),
        );
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        assert_eq!(
            activity.view(&session, &json!({"tab":"requests"})).unwrap()["log"]["records"][0]["request_id"],
            "first"
        );
        dispatch(&activity, &session, "clear", json!({"tab":"requests"})).unwrap();
        assert_eq!(
            activity.view(&session, &json!({"tab":"requests"})).unwrap()["log"]["line_count"],
            0
        );
        append_request(
            &path,
            json!({"ts":"2026-08-01T04:10:05Z","request_id":"second","status":"success"}),
        );
        let records =
            activity.view(&session, &json!({"tab":"requests"})).unwrap()["log"]["records"].clone();
        assert_eq!(records.as_array().unwrap().len(), 1);
        assert_eq!(records[0]["request_id"], "second");
        assert!(!root.path().join("activity-log.jsonl").exists());
        assert!(root.path().join("runtime-state.db").is_file());
    }

    #[test]
    fn production_requests_log_lives_beside_the_install_root() {
        let install = tempfile::tempdir().unwrap();
        let runtime = install.path().join(".litellm-runtime");
        assert_eq!(
            default_requests_log_path(&runtime),
            install.path().join("recent-requests.jsonl")
        );
    }
}
