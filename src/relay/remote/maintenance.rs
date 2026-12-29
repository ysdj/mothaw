use super::*;
use crate::activity::{Outcome, TaskId, TaskResult};
use futures_util::StreamExt;
use std::sync::Mutex as StdMutex;
use tokio::{sync::Notify, time::Instant};
const PERIOD: Duration = Duration::from_secs(1800);
const PEER: Duration = Duration::from_secs(60);
const GROUP_BATCH_RETRY: Duration = Duration::from_secs(7);
const WINDOW: Duration = Duration::from_secs(600);
const DEBOUNCE: Duration = Duration::from_secs(2);
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Job {
    Peer,
    Group,
}
#[derive(Default)]
struct Queue {
    due: BTreeMap<(String, Job), Instant>,
    unavailable: BTreeMap<String, Instant>,
}
impl Queue {
    fn observe(&mut self, id: &str, error: Option<Failure>, now: Instant) {
        let key = (id.to_owned(), Job::Peer);
        if error != Some(recovery::UNAVAILABLE) {
            self.unavailable.remove(id);
        }
        let wait = match error {
            Some(recovery::WAITING) => true,
            Some(recovery::UNAVAILABLE) => {
                now.duration_since(*self.unavailable.entry(id.into()).or_insert(now)) < WINDOW
            }
            _ => false,
        };
        if wait {
            self.due.entry(key).or_insert(now + PEER);
        } else {
            self.due.remove(&key);
        }
    }
    fn group(&mut self, id: &str, at: Instant) {
        let due = self.due.entry((id.into(), Job::Group)).or_insert(at);
        *due = (*due).max(at);
    }
    fn next(&mut self, now: Instant, periodic: Instant) -> Result<(String, Job), Instant> {
        let Some((key, &at)) = self.due.iter().min_by_key(|(_, at)| **at) else {
            return Err(periodic);
        };
        if at > now {
            return Err(periodic.min(at));
        }
        let key = key.clone();
        self.due.remove(&key);
        Ok(key)
    }
}
#[derive(Default)]
pub struct Maintenance {
    queue: StdMutex<Queue>,
    wake: Notify,
}
impl Maintenance {
    pub(super) fn observed(&self, id: &str, error: Option<Failure>) {
        self.queue
            .lock()
            .unwrap()
            .observe(id, error, Instant::now());
        self.wake.notify_one();
    }
    pub(super) fn group(&self, id: &str) {
        self.queue
            .lock()
            .unwrap()
            .group(id, Instant::now() + DEBOUNCE);
        self.wake.notify_one();
    }
}
fn eligible(a: &Value) -> bool {
    a["auto_grouping"] == true && a["login_status"] == "signed_in" && recovery::has_session(a)
}
fn accounts(app: &Shared) -> Result<Value, Failure> {
    parse(read(&app.file)?.as_deref())
}
fn exception_issue(phase: &str, failure: Failure) -> Value {
    let (code, fallback) = failure;
    let (error_type, message) = match code {
        "relay_rate_limited" | "relay_check_rate_limited" => (
            "RelayRateLimitedError",
            "Relay requests are temporarily rate limited".to_owned(),
        ),
        "relay_unreachable" | "relay_check_transport" => {
            ("RelayTransportError", "Relay is unavailable".to_owned())
        }
        "relay_session_rejected" => (
            "RelaySessionRejectedError",
            "Relay login has expired".to_owned(),
        ),
        "relay_session_limit" => (
            "RelaySessionLimitError",
            "Relay login was refused because the account is signed in elsewhere".to_owned(),
        ),
        "relay_login_email_required" => (
            "RelayLoginIdentityError",
            "Relay login needs an email address".to_owned(),
        ),
        "relay_login_rejected" => (
            "RelayPasswordRejectedError",
            "Relay login was rejected".to_owned(),
        ),
        "relay_login_coordination_unavailable" => (
            "RelayLoginCoordinationError",
            "WebDAV login coordination is unavailable".to_owned(),
        ),
        "relay_login_save_coordination_failed" => (
            "RelayLoginCoordinationError",
            "WebDAV did not finish saving the login record".to_owned(),
        ),
        "relay_resources_failed" | "relay_check_resources_failed" => (
            "RelayAccountsError",
            "Relay request was rejected".to_owned(),
        ),
        "relay_balance_unavailable" => (
            "RelayAccountsError",
            "Relay account balance is unavailable".to_owned(),
        ),
        "relay_request_rejected" => (
            "RelayAccountsError",
            "Relay request was rejected".to_owned(),
        ),
        "relay_account_header_rejected" => (
            "RelayAccountsError",
            "Relay rejected the account header".to_owned(),
        ),
        "relay_invalid_response" => (
            "RelayAccountsError",
            "Relay returned an invalid response".to_owned(),
        ),
        "relay_invalid_session_profile" => (
            "RelayAccountsError",
            "Relay returned an invalid session profile".to_owned(),
        ),
        "relay_verification_required" => (
            "RelayVerificationRequiredError",
            "Relay requires additional security verification".to_owned(),
        ),
        _ => ("RelayAccountsError", fallback.to_owned()),
    };
    json!({"phase":phase,"error_type":error_type,"message":message})
}

fn transient_account_skip(failure: Failure) -> bool {
    matches!(failure.0, "relay_login_waiting" | "relay_login_backoff")
}

fn restore_login_failure(failure: Failure) -> bool {
    matches!(
        failure.0,
        "relay_session_rejected"
            | "relay_session_limit"
            | "relay_login_rejected"
            | "relay_login_email_required"
            | "relay_login_coordination_unavailable"
            | "relay_login_save_coordination_failed"
            | "relay_unreachable"
            | "relay_restore_failed"
            | "relay_rate_limited"
            | "relay_resources_failed"
    )
}

fn account_exception_issue(phase: &str, failure: Failure) -> Value {
    let effective = if phase == "check_session" && restore_login_failure(failure) {
        "restore_login"
    } else {
        phase
    };
    exception_issue(effective, failure)
}

fn grouping_cooldown_seconds(app: &Shared, id: &str) -> u64 {
    accounts(app)
        .ok()
        .and_then(|doc| {
            rows(&doc, "accounts")
                .iter()
                .find(|account| text(&account["id"]) == id)
                .and_then(|account| {
                    rows(&doc, "stations")
                        .iter()
                        .find(|station| station["id"] == account["station_id"])
                        .and_then(|station| station["origin"].as_str())
                })
                .map(str::to_owned)
        })
        .map_or(0, |origin| app.relay_http.remaining(&origin).ceil() as u64)
}

fn group_issue(
    phase: &str,
    failure: Failure,
    completed: u64,
    pending: u64,
    cooldown: u64,
) -> Value {
    if phase == "read_groups" {
        let expired = matches!(failure.0, "relay_session_rejected" | "relay_session_limit");
        return json!({
            "phase":"read_groups",
            "pending_operations":1,
            "retry_after_seconds":60.max(cooldown),
            "code":if expired { "login_expired" } else { "unavailable" },
            "message":if expired {
                "Relay login has expired"
            } else {
                "Relay did not provide the API groups and keys needed for automatic grouping"
            },
        });
    }
    json!({
        "phase":"apply_groups",
        "message":"Some relay group changes could not be applied",
        "completed_operations":completed,
        "pending_operations":pending,
        "retry_after_seconds":cooldown,
    })
}

pub(super) fn pending(relay: &super::super::Relay) -> Option<&str> {
    let ops = &relay.operations;
    let id = ops.first()?["account_id"].as_str()?;
    (ops.iter().all(|o| {
        o["account_id"] == id && o["automatic_grouping"] == true && o["scheduled"] == true
    }) && rows(relay.draft.as_ref()?, "accounts")
        .iter()
        .any(|a| a["id"] == id && eligible(a)))
    .then_some(id)
}
async fn run(
    app: &Shared,
    id: &str,
    job: Job,
    periodic: bool,
) -> Result<Value, (&'static str, Failure)> {
    let phase = if job == Job::Group {
        "read_groups"
    } else {
        "check_session"
    };
    let _edit = app.relay_edits.lock().await;
    let (revision, resume) = {
        let core = app.core.lock().map_err(|_| (phase, IO))?;
        let resume = job == Job::Group && pending(&core.relay) == Some(id);
        if !core.provider_ready(&app.file) || (core.relay.dirty() && !resume) {
            return Err((phase, CONFLICT));
        }
        (core.rev, resume)
    };
    let doc = accounts(app).map_err(|error| (phase, error))?;
    let Some(account) = rows(&doc, "accounts").iter().find(|a| a["id"] == id) else {
        return Ok(json!({"applied":true,"completed_operations":0,"pending_operations":0}));
    };
    if !recovery::has_session(account) || (job == Job::Group && !eligible(account)) {
        return Ok(json!({"applied":true,"completed_operations":0,"pending_operations":0}));
    }
    let revision = if resume {
        revision
    } else {
        let result = refresh_account(
            app,
            Caller::Maintenance,
            &json!({"account_id":id,"revision":revision}),
        )
        .await;
        if !matches!(result, Err(CONFLICT)) {
            app.maintenance.observed(id, result.as_ref().err().copied());
        }
        let refreshed = result.map_err(|error| (phase, error))?;
        let groups_available = refreshed["groups_available"] == true;
        if !eligible(account) || (!periodic && job == Job::Peer) {
            if eligible(account) {
                app.maintenance.group(id);
            }
            return Ok(json!({"applied":true,"completed_operations":0,"pending_operations":0}));
        }
        let mut core = app.core.lock().map_err(|_| (phase, IO))?;
        if !core.sync_ready(&app.file) || refreshed["revision"] != core.rev {
            return Err((phase, CONFLICT));
        }
        let baseline = read(&app.file).map_err(|error| (phase, error))?;
        let mut draft = parse(baseline.as_deref()).map_err(|error| (phase, error))?;
        let current = rows(&draft, "accounts")
            .iter()
            .find(|a| a["id"] == id)
            .ok_or((phase, CONFLICT))?;
        if !eligible(current) || !groups_available {
            return Err((phase, FAILED));
        }
        let mut ops = vec![];
        let projected = core.projected().map_err(|error| (phase, error))?;
        mutations::align(
            &mut draft,
            &mut ops,
            "api_key_auto_group_align",
            &json!({"account_id":id}),
            &[&app.current().doc, &projected],
        )
        .map_err(|error| ("apply_groups", error))?;
        if ops.is_empty() {
            return Ok(json!({"applied":true,"completed_operations":0,"pending_operations":0}));
        }
        for operation in &mut ops {
            operation["scheduled"] = true.into();
        }
        core.relay.base = core.rev;
        core.relay.baseline = baseline;
        core.relay.draft = Some(draft);
        core.relay.operations = ops;
        core.rev += 1;
        app.activity.publish(core.rev, "relay.grouping");
        core.rev
    };
    mutations::apply_scheduled(app, id, revision)
        .await
        .map_err(|error| ("apply_groups", error))
}

fn task_for(job: Job) -> crate::activity::TaskId {
    if job == Job::Group {
        TaskId::RelayGroups
    } else {
        TaskId::RelayLogin
    }
}

fn apply_result(value: Value, cooldown: u64) -> TaskResult {
    if value["applied"] == false {
        let completed = value["completed_operations"].as_u64().unwrap_or(0);
        let issues = value["issues"]
            .as_array()
            .is_some_and(|issues| !issues.is_empty());
        return TaskResult {
            outcome: if completed == 0 && issues {
                Outcome::Failed
            } else {
                Outcome::Partial
            },
            detail: Some(group_issue(
                "apply_groups",
                FAILED,
                completed,
                value["pending_operations"].as_u64().unwrap_or(0),
                cooldown,
            )),
        };
    }
    TaskResult::succeeded()
}

async fn execute_one(app: &Shared, id: &str, job: Job, periodic: bool) -> TaskResult {
    let result = run(app, id, job, periodic).await;
    let failure = result.as_ref().err().map(|(_, failure)| *failure);
    let partial = result
        .as_ref()
        .ok()
        .filter(|value| value["applied"] == false);
    let mut pending_operations = 0u64;
    let cooldown = if job == Job::Group {
        grouping_cooldown_seconds(app, id)
    } else {
        0
    };
    if failure.is_some() || partial.is_some() {
        let pending = app
            .core
            .lock()
            .is_ok_and(|core| pending(&core.relay) == Some(id));
        pending_operations = if let Some(value) = partial {
            value["pending_operations"].as_u64().unwrap_or(0)
        } else {
            app.core
                .lock()
                .map_or(0, |core| core.relay.operations.len() as u64)
                .max(1)
        };
        let retry = if job == Job::Group && (failure == Some(CONFLICT) || pending) {
            Some(GROUP_BATCH_RETRY.max(Duration::from_secs(cooldown)))
        } else {
            None
        };
        if failure.is_some() || pending_operations > 0 {
            let mut queue = app.maintenance.queue.lock().unwrap();
            if job == Job::Group {
                let delay = retry.unwrap_or(
                    PEER + Duration::from_secs(u64::from(uuid::Uuid::new_v4().as_bytes()[0] % 31)),
                );
                queue.group(id, Instant::now() + delay);
            } else if failure == Some(CONFLICT) && !periodic {
                queue.due.insert((id.into(), job), Instant::now() + PEER);
            }
        }
    }
    match result {
        Ok(value) => apply_result(value, cooldown),
        Err((_, failure)) if failure == CONFLICT => TaskResult::skipped(),
        Err((_, failure)) if transient_account_skip(failure) => TaskResult::skipped(),
        Err((phase @ ("read_groups" | "apply_groups"), failure)) => {
            TaskResult::failed(group_issue(phase, failure, 0, pending_operations, cooldown))
        }
        Err((phase, failure)) => TaskResult::failed(account_exception_issue(phase, failure)),
    }
}

async fn execute_batch(
    app: &Shared,
    task: crate::activity::TaskId,
    jobs: Vec<(String, Job, bool)>,
) {
    if jobs.is_empty() {
        return;
    }
    app.activity.scheduled.begin(task);
    let mut outcomes = Vec::with_capacity(jobs.len());
    for (id, job, periodic) in jobs {
        outcomes.push(execute_one(app, &id, job, periodic).await);
    }
    app.activity.scheduled.finish_batch(task, outcomes);
}
async fn maintenance_loop(app: Shared) {
    use crate::activity::{Outcome, TaskId};
    let state = &app.maintenance;
    if let Ok(core) = app.core.lock()
        && let Some(id) = pending(&core.relay)
    {
        state.group(id);
    }
    let mut periodic = Instant::now() + PERIOD;
    loop {
        let now = Instant::now();
        if now >= periodic {
            periodic = now + PERIOD;
            match accounts(&app) {
                Ok(doc) => {
                    let mut peers = Vec::new();
                    let mut groups = Vec::new();
                    for a in rows(&doc, "accounts") {
                        let id = text(&a["id"]).to_owned();
                        if id.is_empty() || !recovery::has_session(a) {
                            continue;
                        }
                        let job = if eligible(a) { Job::Group } else { Job::Peer };
                        if state
                            .queue
                            .lock()
                            .unwrap()
                            .due
                            .contains_key(&(id.clone(), job))
                        {
                            continue;
                        }
                        match job {
                            Job::Peer => peers.push((id, job, true)),
                            Job::Group => groups.push((id, job, true)),
                        }
                    }
                    execute_batch(&app, TaskId::RelayLogin, peers).await;
                    execute_batch(&app, TaskId::RelayGroups, groups).await;
                }
                Err(e) => {
                    for task in [TaskId::RelayLogin, TaskId::RelayGroups] {
                        app.activity.scheduled.begin(task);
                        app.activity.scheduled.finish(
                            task,
                            Outcome::Failed,
                            exception_issue("load_accounts", e),
                        );
                    }
                }
            }
            continue;
        }
        let planned = state.queue.lock().unwrap().due.values().copied().min();
        let next_periodic = periodic.min(planned.unwrap_or(periodic));
        app.activity
            .scheduled
            .plan(TaskId::RelayLogin, Some(PERIOD), Some(next_periodic));
        app.activity
            .scheduled
            .plan(TaskId::RelayGroups, Some(PERIOD), planned);
        let next = state.queue.lock().unwrap().next(now, periodic);
        match next {
            Ok((id, job)) => execute_batch(&app, task_for(job), vec![(id, job, false)]).await,
            Err(deadline) => {
                tokio::select! {_=state.wake.notified()=>{},_=tokio::time::sleep_until(deadline)=>{}}
            }
        }
    }
}

pub async fn scheduler(app: Shared) {
    tokio::join!(maintenance_loop(app.clone()), balance_loop(app));
}

// Profile-only polling keeps the five-minute negative balance cadence separate
// from the slower resource and automatic-grouping refresh.
fn balance_unavailable() -> Value {
    exception_issue("read_balance", ("relay_balance_unavailable", ""))
}

fn payload_refuses_session(payload: &Value) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };
    if messages_reject_account_header(payload) {
        return false;
    }
    if payload["success"] != false
        && !matches!(payload["code"].as_i64(), Some(401 | 403))
        && !matches!(payload["code"].as_str(), Some("401" | "403"))
    {
        return false;
    }
    let message = ["message", "error", "msg"]
        .into_iter()
        .filter_map(|key| object.get(key)?.as_str())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    [
        "未登录",
        "登录已过期",
        "未登錄",
        "登錄已過期",
        "not logged in",
        "login has expired",
        "login expired",
        "session expired",
        "invalid session",
        "invalid refresh token",
        "refresh token expired",
        "刷新令牌无效",
        "刷新令牌已过期",
        "please log in",
        "please sign in",
        "unauthorized",
        "authentication required",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

fn messages_reject_account_header(payload: &Value) -> bool {
    ["message", "error", "msg"]
        .into_iter()
        .filter_map(|key| payload[key].as_str())
        .any(|message| message.to_lowercase().contains("new-api-user"))
}

fn payload_data(payload: Value) -> Value {
    let mut current = payload;
    for _ in 0..3 {
        let Some(next) = current
            .as_object()
            .filter(|object| object.contains_key("data"))
            .and_then(|object| object.get("data"))
            .cloned()
        else {
            break;
        };
        current = next;
    }
    current
}

async fn balance_request(
    station: &Station,
    path: &str,
    headers: HeaderMap,
) -> Result<Value, Value> {
    let response = station
        .http
        .scheduled_balance(&station.client, &station.base, path, headers)
        .await
        .map_err(|failure| exception_issue("read_balance", failure))?;
    let payload = serde_json::from_slice::<Value>(&response.body).ok();
    if let Some(payload) = &payload {
        if payload["code"].as_str() == Some("SECURITY_PROOF_REQUIRED") {
            return Err(exception_issue(
                "read_balance",
                ("relay_verification_required", ""),
            ));
        }
        if messages_reject_account_header(payload) {
            return Err(exception_issue(
                "read_balance",
                ("relay_account_header_rejected", ""),
            ));
        }
    }
    if response.status == 401 || payload.as_ref().is_some_and(payload_refuses_session) {
        return Err(exception_issue(
            "read_balance",
            ("relay_session_rejected", ""),
        ));
    }
    if !(200..300).contains(&response.status) {
        return Err(exception_issue(
            "read_balance",
            ("relay_request_rejected", ""),
        ));
    }
    payload.ok_or_else(|| exception_issue("read_balance", ("relay_invalid_response", "")))
}

async fn read_station_balance(station: &Station) -> Result<f64, Value> {
    let raw = balance_request(
        station,
        if station.newapi {
            "/api/user/self"
        } else {
            "/api/v1/user/profile"
        },
        station.headers.clone(),
    )
    .await?;
    if raw["success"] == false
        || (!station.newapi
            && raw.get("code").is_some_and(|code| {
                !matches!(code.as_i64(), Some(0)) && !matches!(code.as_str(), Some("0"))
            }))
    {
        return Err(balance_unavailable());
    }
    let profile = payload_data(raw);
    if !profile.is_object() {
        return Err(balance_unavailable());
    }
    if !station.newapi {
        return number(&profile["balance"])
            .filter(|amount| amount.is_finite())
            .ok_or_else(balance_unavailable);
    }
    let amount = number(&profile["quota"])
        .filter(|amount| amount.is_finite())
        .ok_or_else(balance_unavailable)?;
    let unit = match crate::relay::quota::cached(&station.base) {
        Some(unit) => unit,
        None => {
            let public = balance_request(station, "/api/status", HeaderMap::new())
                .await
                .map_err(|_| balance_unavailable())?;
            let public = payload_data(public);
            let unit = number(&public["quota_per_unit"])
                .filter(|unit| unit.is_finite() && *unit > 0.0)
                .ok_or_else(balance_unavailable)?;
            crate::relay::quota::remember(&station.base, unit);
            unit
        }
    };
    let money = amount / unit;
    money
        .is_finite()
        .then_some(money)
        .ok_or_else(balance_unavailable)
}

fn has_balance_session(account: &Value) -> bool {
    !text(&account["session"]["cookie"]).is_empty()
        || !text(&account["session"]["access_token"]).is_empty()
}

async fn refresh_balance(app: &Shared, id: &str) -> TaskResult {
    let _session = app.relay_sessions.lock(id).await;
    let source = match accounts(app) {
        Ok(source) => source,
        Err(failure) => {
            return TaskResult::failed(exception_issue("refresh_balances", failure));
        }
    };
    let Some(before) = rows(&source, "accounts")
        .iter()
        .find(|a| a["id"] == id)
        .cloned()
    else {
        return TaskResult::skipped();
    };
    let reading = if !has_balance_session(&before) {
        Err(json!({"phase":"read_balance","message":"No saved relay session"}))
    } else {
        match Station::new(app, &source, &before) {
            Ok(station) => {
                match tokio::time::timeout(Duration::from_secs(30), read_station_balance(&station))
                    .await
                {
                    Ok(result) => result,
                    Err(_) => Err(exception_issue(
                        "read_balance",
                        ("relay_unreachable", "Relay is unavailable"),
                    )),
                }
            }
            Err(failure) => Err(exception_issue("read_balance", failure)),
        }
    };
    drop(_session);
    let _edit = app.relay_edits.lock().await;
    let mut core = match app.core.lock() {
        Ok(core) => core,
        Err(_) => return TaskResult::failed(exception_issue("refresh_balances", IO)),
    };
    let Some(raw) = (match read(&app.file) {
        Ok(raw) => raw,
        Err(failure) => return TaskResult::failed(exception_issue("refresh_balances", failure)),
    }) else {
        return TaskResult::skipped();
    };
    if core.relay.dirty() && core.relay.baseline.as_deref() != Some(&raw) {
        return TaskResult::skipped();
    }
    let mut current = match parse(Some(&raw)) {
        Ok(current) => current,
        Err(failure) => return TaskResult::failed(exception_issue("refresh_balances", failure)),
    };
    let Some(account) = list(&mut current, "accounts")
        .iter_mut()
        .find(|a| a["id"] == id)
    else {
        return TaskResult::skipped();
    };
    if [
        "station_id",
        "type",
        "username",
        "session",
        "balance",
        "balance_observed_at",
        "login_status",
    ]
    .iter()
    .any(|field| account[*field] != before[*field])
    {
        return TaskResult::skipped();
    }
    if let Err(issue) = &reading
        && text(&account["balance_observed_at"]).is_empty()
    {
        return TaskResult::failed(issue.clone());
    }
    let observed = if reading.is_ok() {
        chrono::Utc::now().to_rfc3339()
    } else {
        String::new()
    };
    if let Ok(value) = &reading {
        account["balance"] = (*value).into();
    }
    account["balance_observed_at"] = observed.into();
    let updated = account.clone();
    let serialized = match serde_json::to_string_pretty(&crate::relay::durable_document(&current)) {
        Ok(serialized) => serialized,
        Err(_) => return TaskResult::failed(exception_issue("refresh_balances", IO)),
    };
    if save(
        &crate::relay::data_path(&app.file, "relay-accounts.json"),
        &serialized,
    )
    .is_err()
    {
        return TaskResult::failed(exception_issue("refresh_balances", IO));
    }
    core.reset_disk_domains(app, &["relay_accounts"]);
    if let Some(draft) = &mut core.relay.draft {
        if let Some(row) = list(draft, "accounts").iter_mut().find(|row| {
            row["id"] == id
                && ["station_id", "type", "username"]
                    .iter()
                    .all(|field| row[*field] == before[*field])
        }) {
            row["balance"] = updated["balance"].clone();
            row["balance_observed_at"] = updated["balance_observed_at"].clone();
        }
        core.relay.baseline = Some(serialized);
    }
    core.rev += 1;
    app.activity.publish(core.rev, "relay.balance");
    match reading {
        Ok(_) => TaskResult::succeeded(),
        Err(issue) => TaskResult::failed(issue),
    }
}

async fn balance_loop(app: Shared) {
    use crate::activity::{Outcome, TaskId};
    let mut eligible_since: BTreeMap<String, Instant> = BTreeMap::new();
    let mut attempted: BTreeMap<String, Instant> = BTreeMap::new();
    loop {
        let now = Instant::now();
        let wall = chrono::Utc::now();
        let mut next = now + Duration::from_secs(60);
        let mut negative_due: Option<Instant> = None;
        let mut signed_in_due: Option<Instant> = None;
        let negative_seconds = app.settings.interval(0);
        let signed_in_seconds = app.settings.interval(1);
        let mut eligible = std::collections::BTreeSet::new();
        let mut due_jobs: Vec<(TaskId, String)> = Vec::new();
        let doc = match accounts(&app) {
            Ok(doc) => doc,
            Err(error) => {
                for task in [TaskId::RelayNegativeBalance, TaskId::RelaySignedInBalance] {
                    app.activity.scheduled.begin(task);
                    app.activity.scheduled.finish(
                        task,
                        Outcome::Failed,
                        exception_issue("read_schedule", error),
                    );
                    app.activity.scheduled.plan(
                        task,
                        Some(if task == TaskId::RelayNegativeBalance {
                            negative_seconds
                        } else {
                            signed_in_seconds
                        }),
                        Some(now + Duration::from_secs(60)),
                    );
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(now + Duration::from_secs(60)) => {},
                    _ = app.settings.notify.notified() => {},
                }
                continue;
            }
        };
        for account in rows(&doc, "accounts") {
            let id = text(&account["id"]).to_owned();
            if id.is_empty() {
                continue;
            }
            let balance_is_negative = account["balance"]
                .as_f64()
                .is_some_and(|v| v.is_finite() && v <= 0.);
            let negative = balance_is_negative && !negative_seconds.is_zero();
            let signed_in =
                !negative && account["login_status"] == "signed_in" && !signed_in_seconds.is_zero();
            if !negative && !signed_in {
                continue;
            }
            let (task, interval, task_due) = if negative {
                (
                    TaskId::RelayNegativeBalance,
                    negative_seconds,
                    &mut negative_due,
                )
            } else {
                (
                    TaskId::RelaySignedInBalance,
                    signed_in_seconds,
                    &mut signed_in_due,
                )
            };
            eligible.insert(id.clone());
            let since = *eligible_since.entry(id.clone()).or_insert(now);
            let from_reading = account["balance_observed_at"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .and_then(|at| (wall - at.with_timezone(&chrono::Utc)).to_std().ok())
                .map(|age| now.checked_sub(age).unwrap_or(now));
            let anchor = attempted
                .get(&id)
                .copied()
                .into_iter()
                .chain(from_reading)
                .max()
                .unwrap_or(since);
            let due = anchor + interval;
            *task_due = Some((*task_due).map_or(due, |previous| previous.min(due)));
            if due <= now {
                attempted.insert(id.clone(), now);
                due_jobs.push((task, id));
            } else {
                next = next.min(due);
            }
        }
        eligible_since.retain(|id, _| eligible.contains(id));
        attempted.retain(|id, _| eligible.contains(id));
        app.activity.scheduled.plan(
            TaskId::RelayNegativeBalance,
            Some(negative_seconds),
            negative_due,
        );
        app.activity.scheduled.plan(
            TaskId::RelaySignedInBalance,
            Some(signed_in_seconds),
            signed_in_due,
        );
        if !due_jobs.is_empty() {
            let has_negative = due_jobs
                .iter()
                .any(|(task, _)| *task == TaskId::RelayNegativeBalance);
            let has_signed_in = due_jobs
                .iter()
                .any(|(task, _)| *task == TaskId::RelaySignedInBalance);
            if has_negative {
                app.activity.scheduled.begin(TaskId::RelayNegativeBalance);
            }
            if has_signed_in {
                app.activity.scheduled.begin(TaskId::RelaySignedInBalance);
            }
            let mut negative_outcomes = Vec::new();
            let mut signed_in_outcomes = Vec::new();
            // RelayHttp serializes requests to the same station.
            let shared = &app;
            let mut readings = futures_util::stream::iter(due_jobs)
                .map(|(task, id)| async move { (task, refresh_balance(shared, &id).await) })
                .buffered(8);
            while let Some((task, outcome)) = readings.next().await {
                if task == TaskId::RelayNegativeBalance {
                    negative_outcomes.push(outcome);
                } else {
                    signed_in_outcomes.push(outcome);
                }
            }
            if has_negative {
                app.activity
                    .scheduled
                    .finish_batch(TaskId::RelayNegativeBalance, negative_outcomes);
            }
            if has_signed_in {
                app.activity
                    .scheduled
                    .finish_batch(TaskId::RelaySignedInBalance, signed_in_outcomes);
            }
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(next.max(Instant::now())) => {},
            _ = app.settings.notify.notified() => {},
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coordination_window_and_group_debounce() {
        let mut q = Queue::default();
        let t = Instant::now();
        let end = t + PERIOD;
        q.observe("a", Some(recovery::UNAVAILABLE), t);
        q.group("b", t + DEBOUNCE);
        q.group("b", t + DEBOUNCE + DEBOUNCE);
        assert_eq!(
            q.next(t + DEBOUNCE, end).err(),
            Some(t + DEBOUNCE + DEBOUNCE)
        );
        assert!(matches!(
            q.next(t + DEBOUNCE + DEBOUNCE, end),
            Ok((_, Job::Group))
        ));
        for i in 1..=10 {
            let now = t + PEER * i;
            assert!(matches!(q.next(now, end), Ok((_, Job::Peer))));
            q.observe("a", Some(recovery::UNAVAILABLE), now);
        }
        assert_eq!(q.next(t + WINDOW, end).err(), Some(end));
        q.observe("a", Some(recovery::WAITING), t + WINDOW);
        assert_eq!(q.next(t + WINDOW, end).err(), Some(t + WINDOW + PEER));
        q.observe("a", None, t + WINDOW);
        assert_eq!(q.next(t + WINDOW, end).err(), Some(end));
    }

    #[test]
    fn account_issue_payloads_match_original_phases_types_and_messages() {
        assert_eq!(
            account_exception_issue(
                "check_session",
                ("relay_check_transport", "Relay is unavailable"),
            ),
            json!({
                "phase": "check_session",
                "error_type": "RelayTransportError",
                "message": "Relay is unavailable",
            })
        );
        assert_eq!(
            account_exception_issue(
                "check_session",
                ("relay_unreachable", "Relay is unavailable"),
            ),
            json!({
                "phase": "restore_login",
                "error_type": "RelayTransportError",
                "message": "Relay is unavailable",
            })
        );
        assert_eq!(
            account_exception_issue(
                "check_session",
                (
                    "relay_check_resources_failed",
                    "Relay resources unavailable",
                ),
            ),
            json!({
                "phase": "check_session",
                "error_type": "RelayAccountsError",
                "message": "Relay request was rejected",
            })
        );
        assert_eq!(
            account_exception_issue(
                "check_session",
                (
                    "relay_invalid_session_profile",
                    "Relay returned an invalid session profile",
                ),
            ),
            json!({
                "phase": "check_session",
                "error_type": "RelayAccountsError",
                "message": "Relay returned an invalid session profile",
            })
        );
        assert_eq!(
            account_exception_issue(
                "check_session",
                ("relay_check_rate_limited", "Relay requests are paused",),
            ),
            json!({
                "phase": "check_session",
                "error_type": "RelayRateLimitedError",
                "message": "Relay requests are temporarily rate limited",
            })
        );
        assert_eq!(
            account_exception_issue(
                "check_session",
                ("relay_session_limit", "Relay login was refused"),
            ),
            json!({
                "phase": "restore_login",
                "error_type": "RelaySessionLimitError",
                "message": "Relay login was refused because the account is signed in elsewhere",
            })
        );
        assert_eq!(
            account_exception_issue(
                "check_session",
                (
                    "relay_login_save_coordination_failed",
                    "WebDAV did not finish saving the login record"
                ),
            ),
            json!({
                "phase": "restore_login",
                "error_type": "RelayLoginCoordinationError",
                "message": "WebDAV did not finish saving the login record",
            })
        );
        assert_eq!(
            account_exception_issue(
                "check_session",
                (
                    "relay_login_coordination_unavailable",
                    "Shared relay login coordination is unavailable"
                ),
            ),
            json!({
                "phase": "restore_login",
                "error_type": "RelayLoginCoordinationError",
                "message": "WebDAV login coordination is unavailable",
            })
        );
    }

    #[test]
    fn transient_login_recovery_results_are_skipped() {
        assert!(transient_account_skip((
            "relay_login_waiting",
            "Waiting for another device to publish the relay session"
        )));
        assert!(transient_account_skip((
            "relay_login_backoff",
            "The station recently rejected session recovery; try again later"
        )));
        assert!(!transient_account_skip((
            "relay_login_coordination_unavailable",
            "Shared relay login coordination is unavailable"
        )));
    }

    #[test]
    fn initial_maintenance_failures_keep_their_check_session_stage() {
        assert_eq!(
            super::super::check_failure(
                Caller::Maintenance,
                ("relay_unreachable", "Relay is unavailable"),
            ),
            ("relay_check_transport", "Relay is unavailable")
        );
        assert_eq!(
            super::super::check_failure(
                Caller::Maintenance,
                ("relay_rate_limited", "Relay requests are paused"),
            ),
            ("relay_check_rate_limited", "Relay requests are paused")
        );
        assert_eq!(
            super::super::check_failure(
                Caller::Maintenance,
                ("relay_resources_failed", "Relay resources unavailable"),
            ),
            (
                "relay_check_resources_failed",
                "Relay resources unavailable"
            )
        );
    }

    #[test]
    fn group_issue_payloads_keep_original_explicit_fields() {
        assert_eq!(
            group_issue(
                "read_groups",
                ("relay_session_rejected", "Relay rejected the saved session"),
                0,
                1,
                0,
            ),
            json!({
                "phase": "read_groups",
                "pending_operations": 1,
                "retry_after_seconds": 60,
                "code": "login_expired",
                "message": "Relay login has expired",
            })
        );
        assert_eq!(
            group_issue(
                "apply_groups",
                ("relay_resources_failed", "Relay resources unavailable"),
                8,
                2,
                9,
            ),
            json!({
                "phase": "apply_groups",
                "message": "Some relay group changes could not be applied",
                "completed_operations": 8,
                "pending_operations": 2,
                "retry_after_seconds": 9,
            })
        );
        let partial = apply_result(
            json!({"applied":false,"completed_operations":8,"pending_operations":1}),
            7,
        );
        assert_eq!(partial.outcome, Outcome::Partial);
        assert_eq!(
            partial.detail.unwrap(),
            json!({
                "phase": "apply_groups",
                "message": "Some relay group changes could not be applied",
                "completed_operations": 8,
                "pending_operations": 1,
                "retry_after_seconds": 7,
            })
        );
        let failed = apply_result(
            json!({
                "applied":false,
                "completed_operations":0,
                "pending_operations":1,
                "issues":[{"code":"relay_apply"}]
            }),
            7,
        );
        assert_eq!(failed.outcome, Outcome::Failed);
        assert_eq!(
            failed.detail.unwrap(),
            json!({
                "phase": "apply_groups",
                "message": "Some relay group changes could not be applied",
                "completed_operations": 0,
                "pending_operations": 1,
                "retry_after_seconds": 7,
            })
        );
    }

    #[test]
    fn balance_issue_payloads_use_original_exception_names_and_messages() {
        for (failure, error_type, message) in [
            (
                ("relay_unreachable", "Relay is unavailable"),
                "RelayTransportError",
                "Relay is unavailable",
            ),
            (
                ("relay_rate_limited", "Relay requests are paused"),
                "RelayRateLimitedError",
                "Relay requests are temporarily rate limited",
            ),
            (
                ("relay_balance_unavailable", ""),
                "RelayAccountsError",
                "Relay account balance is unavailable",
            ),
            (
                ("relay_request_rejected", ""),
                "RelayAccountsError",
                "Relay request was rejected",
            ),
        ] {
            assert_eq!(
                exception_issue("read_balance", failure),
                json!({
                    "phase": "read_balance",
                    "error_type": error_type,
                    "message": message,
                })
            );
        }
    }
}
