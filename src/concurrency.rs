use crate::launcher_settings::DEPLOYMENT_CONCURRENCY_FILE_ENV as FILE_ENV;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Notify;

pub(crate) const SETTING: &str = "YOUNG_ROUTER_MODEL_CONCURRENCY_LIMIT";
const DEFAULT_LIMIT: usize = 128;
const REQUEST_TIMEOUT_ENV: &str = "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS";
const DEFAULT_REQUEST_TIMEOUT_SECONDS: f64 = 7200.0;
const LEASE_MARGIN_SECONDS: f64 = 120.0;
const MIN_LEASE_SECONDS: f64 = 300.0;
const WAIT_INTERVAL: Duration = Duration::from_millis(250);

static DEFAULT_CONCURRENCY: AtomicUsize = AtomicUsize::new(DEFAULT_LIMIT);
static CHANGE: OnceLock<Notify> = OnceLock::new();
static RESET_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn changed() -> &'static Notify {
    CHANGE.get_or_init(Notify::new)
}

pub(crate) fn default_limit() -> usize {
    DEFAULT_CONCURRENCY.load(Ordering::Relaxed)
}

pub(crate) fn set_default_limit(limit: usize) {
    if DEFAULT_CONCURRENCY.swap(limit, Ordering::AcqRel) != limit {
        changed().notify_waiters();
    }
}

#[derive(Default)]
struct State {
    in_use: usize,
    next_ticket: u64,
    queue: VecDeque<u64>,
}

#[derive(Clone)]
struct SharedConfig {
    path: PathBuf,
    deployment: String,
    lease_seconds: f64,
}

#[derive(Clone)]
struct SharedLease {
    path: PathBuf,
    key: String,
    lease_seconds: f64,
}

/// One deployment's live slot cap.
///
/// A route with its own `max_concurrency` keeps that cap. Routes without one
/// read the runtime setting for every claim, so applying a new value moves both
/// new and already-waiting requests without rebuilding the route table.
pub struct Slots {
    explicit: Option<usize>,
    state: Mutex<State>,
    notify: Notify,
    shared: Mutex<Option<SharedConfig>>,
}

impl Slots {
    pub fn new(explicit: Option<usize>) -> Self {
        Self {
            explicit,
            state: Mutex::new(State::default()),
            notify: Notify::new(),
            shared: Mutex::new(None),
        }
    }

    fn limit(&self) -> usize {
        self.explicit.unwrap_or_else(default_limit)
    }

    /// The cap currently applied to this deployment.  Zero deliberately means
    /// unlimited, matching the gateway's route override contract.
    pub(crate) fn capacity(&self) -> usize {
        self.limit()
    }

    /// Number of live slots for this route, from the shared lease document
    /// when one is configured (the same source the route acquisition uses).
    pub(crate) fn active_count(&self) -> Option<usize> {
        if let Some(shared) = self.shared() {
            return counts(&shared.path)
                .map(|values| values.get(&shared.deployment).copied().unwrap_or(0));
        }
        Some(self.state.lock().unwrap().in_use)
    }

    fn shared(&self) -> Option<SharedConfig> {
        self.shared.lock().unwrap().clone()
    }

    pub(crate) fn configure(&self, deployment: &str, config_path: &Path) {
        let deployment = deployment.trim();
        if deployment.is_empty() {
            return;
        }
        let directory = state_directory(config_path);
        let path = std::env::var_os(FILE_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| directory.join("deployment-concurrency.json"));
        *self.shared.lock().unwrap() = Some(SharedConfig {
            path: path.clone(),
            deployment: deployment.to_owned(),
            lease_seconds: lease_seconds(Some(&directory)),
        });
        let reset = RESET_PATHS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap()
            .insert(path.clone());
        if reset {
            let _ = reset_leases(&path);
        }
    }

    #[cfg(test)]
    fn configure_shared(&self, deployment: &str, path: PathBuf, lease_seconds: f64) {
        *self.shared.lock().unwrap() = Some(SharedConfig {
            path,
            deployment: deployment.to_owned(),
            lease_seconds,
        });
    }

    pub fn try_acquire_owned(self: &Arc<Self>) -> Option<Permit> {
        if let Some(shared) = self.shared() {
            return self.try_acquire_shared(&shared);
        }
        let mut state = self.state.lock().unwrap();
        let limit = self.limit();
        if limit > 0 && (!state.queue.is_empty() || state.in_use >= limit) {
            return None;
        }
        state.in_use += 1;
        Some(Permit {
            slots: self.clone(),
            local: true,
            shared: None,
        })
    }

    pub async fn acquire_owned(self: &Arc<Self>) -> Result<Permit, Infallible> {
        if let Some(shared) = self.shared() {
            return Ok(self.acquire_shared(shared).await);
        }
        let ticket = {
            let mut state = self.state.lock().unwrap();
            let ticket = state.next_ticket;
            state.next_ticket = state.next_ticket.wrapping_add(1);
            state.queue.push_back(ticket);
            ticket
        };
        let mut waiter = Waiter {
            slots: self.clone(),
            ticket,
            queued: true,
        };
        loop {
            let local = self.notify.notified();
            tokio::pin!(local);
            local.as_mut().enable();
            let global = changed().notified();
            tokio::pin!(global);
            global.as_mut().enable();

            let granted = {
                let mut state = self.state.lock().unwrap();
                let limit = self.limit();
                let head = state.queue.front() == Some(&ticket);
                if limit == 0 || (head && state.in_use < limit) {
                    if head {
                        state.queue.pop_front();
                    } else {
                        state.queue.retain(|queued| *queued != ticket);
                    }
                    state.in_use += 1;
                    true
                } else {
                    false
                }
            };
            if granted {
                waiter.queued = false;
                return Ok(Permit {
                    slots: self.clone(),
                    local: true,
                    shared: None,
                });
            }
            tokio::select! {
                _ = &mut local => {},
                _ = &mut global => {},
            }
        }
    }

    fn try_acquire_shared(self: &Arc<Self>, shared: &SharedConfig) -> Option<Permit> {
        let cap = self.limit();
        if cap == 0 {
            return Some(Permit {
                slots: self.clone(),
                local: false,
                shared: None,
            });
        }
        let key = lease_key(&shared.deployment);
        if claim_shared(
            &shared.path,
            &key,
            &shared.deployment,
            cap,
            None,
            None,
            shared.lease_seconds,
        ) {
            Some(Permit {
                slots: self.clone(),
                local: false,
                shared: Some(SharedLease {
                    path: shared.path.clone(),
                    key,
                    lease_seconds: shared.lease_seconds,
                }),
            })
        } else {
            None
        }
    }

    async fn acquire_shared(self: &Arc<Self>, shared: SharedConfig) -> Permit {
        let cap = self.limit();
        if cap == 0 {
            return Permit {
                slots: self.clone(),
                local: false,
                shared: None,
            };
        }
        let key = lease_key(&shared.deployment);
        let requested_at = epoch();
        let _ = queue_shared(
            &shared.path,
            &key,
            &shared.deployment,
            requested_at,
            shared.lease_seconds,
        );
        let mut waiter = SharedWaiter {
            path: shared.path.clone(),
            ticket: key.clone(),
            lease_seconds: shared.lease_seconds,
            queued: true,
        };
        loop {
            if claim_shared(
                &shared.path,
                &key,
                &shared.deployment,
                cap,
                Some(requested_at),
                Some(&key),
                shared.lease_seconds,
            ) {
                waiter.queued = false;
                return Permit {
                    slots: self.clone(),
                    local: false,
                    shared: Some(SharedLease {
                        path: shared.path.clone(),
                        key,
                        lease_seconds: shared.lease_seconds,
                    }),
                };
            }
            tokio::time::sleep(WAIT_INTERVAL).await;
        }
    }
}

struct Waiter {
    slots: Arc<Slots>,
    ticket: u64,
    queued: bool,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if !self.queued {
            return;
        }
        let mut state = self.slots.state.lock().unwrap();
        let was_head = state.queue.front() == Some(&self.ticket);
        state.queue.retain(|queued| *queued != self.ticket);
        drop(state);
        if was_head {
            self.slots.notify.notify_waiters();
        }
    }
}

struct SharedWaiter {
    path: PathBuf,
    ticket: String,
    lease_seconds: f64,
    queued: bool,
}

impl Drop for SharedWaiter {
    fn drop(&mut self) {
        if self.queued {
            let _ = release_shared(&self.path, &[], &[self.ticket.clone()], self.lease_seconds);
        }
    }
}

pub struct Permit {
    slots: Arc<Slots>,
    local: bool,
    shared: Option<SharedLease>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        if self.local {
            let mut state = self.slots.state.lock().unwrap();
            debug_assert!(state.in_use > 0);
            state.in_use = state.in_use.saturating_sub(1);
            drop(state);
            self.slots.notify.notify_waiters();
        }
        if let Some(lease) = self.shared.take() {
            let _ = release_shared(&lease.path, &[lease.key], &[], lease.lease_seconds);
        }
    }
}

fn epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub(crate) fn state_directory(config_path: &Path) -> PathBuf {
    for name in ["LITELLM_RUNTIME_ROOT", "YOUNG_ROUTER_HOME"] {
        if let Some(root) = std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
        {
            return if root.ends_with(".litellm-runtime") {
                root
            } else {
                root.join(".litellm-runtime")
            };
        }
    }
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    if parent
        .file_name()
        .is_some_and(|name| name == ".litellm-runtime")
    {
        parent.to_owned()
    } else {
        parent.join(".litellm-runtime")
    }
}

fn lease_seconds(directory: Option<&Path>) -> f64 {
    let mut configured = std::env::var(REQUEST_TIMEOUT_ENV).ok();
    if configured
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
        && let Some(directory) = directory
        && let Some(root) = directory.parent()
        && let Ok(raw) = std::fs::read_to_string(root.join("runtime-settings.env"))
    {
        configured = raw.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == REQUEST_TIMEOUT_ENV).then(|| value.trim().to_owned())
        });
    }
    let timeout = configured
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECONDS);
    MIN_LEASE_SECONDS.max(timeout + LEASE_MARGIN_SECONDS)
}

fn lease_key(deployment: &str) -> String {
    format!(
        "{deployment}|{}|{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    )
}

fn finite_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn pid_alive(pid: Option<i64>) -> Option<bool> {
    let pid = pid.filter(|pid| *pid > 0)?;
    #[cfg(unix)]
    {
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if result == 0 {
            return Some(true);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ESRCH) => Some(false),
            Some(libc::EPERM) => Some(true),
            _ => None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

fn clean_lease(value: &Value, now: f64, ttl: f64) -> Option<Value> {
    let state = value.as_object()?;
    let deployment = state.get("deployment")?.as_str()?.trim();
    if deployment.is_empty() {
        return None;
    }
    let claimed_at = finite_number(state.get("claimed_at")?)?;
    if claimed_at <= 0.0 || now - claimed_at > ttl {
        return None;
    }
    if pid_alive(state.get("pid").and_then(Value::as_i64)) == Some(false) {
        return None;
    }
    let mut cleaned = state.clone();
    cleaned.insert("deployment".into(), deployment.into());
    cleaned.insert("claimed_at".into(), claimed_at.into());
    Some(Value::Object(cleaned))
}

fn clean_waiter(value: &Value, now: f64, ttl: f64) -> Option<Value> {
    let state = value.as_object()?;
    let deployment = state.get("deployment")?.as_str()?.trim();
    if deployment.is_empty() {
        return None;
    }
    let requested_at = finite_number(state.get("requested_at")?)?;
    if requested_at <= 0.0 || now - requested_at > ttl {
        return None;
    }
    if pid_alive(state.get("pid").and_then(Value::as_i64)) == Some(false) {
        return None;
    }
    Some(value.clone())
}

fn prune_map(map: &mut Map<String, Value>, now: f64, ttl: f64, waiter: bool) {
    map.retain(|_, value| {
        let cleaned = if waiter {
            clean_waiter(value, now, ttl)
        } else {
            clean_lease(value, now, ttl)
        };
        if let Some(cleaned) = cleaned {
            *value = cleaned;
            true
        } else {
            false
        }
    });
}

fn state_maps(payload: &mut Map<String, Value>, now: f64, ttl: f64) {
    payload.insert("schema_version".into(), 1.into());
    for (name, waiter) in [("leases", false), ("waiters", true)] {
        let entry = payload.entry(name).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        prune_map(entry.as_object_mut().unwrap(), now, ttl, waiter);
    }
}

fn update_shared<T>(
    path: &Path,
    read_only: bool,
    callback: impl FnOnce(&mut Map<String, Value>, f64, f64) -> T,
    ttl: f64,
) -> Option<T> {
    let operation = |payload: &mut Map<String, Value>| {
        let now = epoch();
        state_maps(payload, now, ttl);
        callback(payload, now, ttl)
    };
    if read_only {
        crate::runtime_store::update_document_read_only(path, operation).ok()
    } else {
        crate::runtime_store::update_document(path, operation).ok()
    }
}

fn claim_shared(
    path: &Path,
    lease_key: &str,
    deployment: &str,
    cap: usize,
    requested_at: Option<f64>,
    turn_key: Option<&str>,
    ttl: f64,
) -> bool {
    if lease_key.is_empty() || deployment.is_empty() || cap == 0 {
        return true;
    }
    let ticket = turn_key.unwrap_or(lease_key);
    let result = update_shared(
        path,
        false,
        |payload, now, _ttl| {
            let mut leases = payload
                .remove("leases")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            let mut waiters = payload
                .remove("waiters")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            if let Some(lease) = leases.get_mut(lease_key).and_then(Value::as_object_mut) {
                lease.insert("claimed_at".into(), now.into());
                lease.insert("pid".into(), (std::process::id() as i64).into());
                waiters.remove(ticket);
                payload.insert("leases".into(), Value::Object(leases));
                payload.insert("waiters".into(), Value::Object(waiters));
                return true;
            }
            let in_flight = leases
                .values()
                .filter(|state| state["deployment"].as_str() == Some(deployment))
                .count();
            if in_flight >= cap {
                payload.insert("leases".into(), Value::Object(leases));
                payload.insert("waiters".into(), Value::Object(waiters));
                return false;
            }
            let mine = requested_at
                .filter(|value| value.is_finite())
                .unwrap_or(f64::INFINITY);
            for (wait_key, state) in &waiters {
                if wait_key == ticket || state["deployment"].as_str() != Some(deployment) {
                    continue;
                }
                let Some(theirs) = finite_number(&state["requested_at"]) else {
                    continue;
                };
                if theirs.is_finite() && theirs < mine {
                    payload.insert("leases".into(), Value::Object(leases));
                    payload.insert("waiters".into(), Value::Object(waiters));
                    return false;
                }
            }
            leases.insert(
                lease_key.to_owned(),
                json!({
                    "deployment": deployment,
                    "claimed_at": now,
                    "pid": std::process::id() as i64,
                }),
            );
            waiters.remove(ticket);
            payload.insert("leases".into(), Value::Object(leases));
            payload.insert("waiters".into(), Value::Object(waiters));
            true
        },
        ttl,
    );
    result.unwrap_or(true)
}

fn queue_shared(
    path: &Path,
    turn_key: &str,
    deployment: &str,
    requested_at: f64,
    ttl: f64,
) -> bool {
    if turn_key.is_empty() || deployment.is_empty() || !requested_at.is_finite() {
        return false;
    }
    update_shared(
        path,
        false,
        |payload, now, _ttl| {
            let waiters = payload
                .get_mut("waiters")
                .and_then(Value::as_object_mut)
                .unwrap();
            if let Some(state) = waiters.get_mut(turn_key).and_then(Value::as_object_mut)
                && state.get("deployment").and_then(Value::as_str) == Some(deployment)
            {
                state.insert("pid".into(), (std::process::id() as i64).into());
                state.insert("requested_at".into(), requested_at.into());
                return true;
            }
            waiters.insert(
                turn_key.to_owned(),
                json!({
                    "deployment": deployment,
                    "requested_at": requested_at,
                    "pid": std::process::id() as i64,
                    "queued_at": now,
                }),
            );
            true
        },
        ttl,
    )
    .unwrap_or(false)
}

fn release_shared(path: &Path, lease_keys: &[String], ticket_keys: &[String], ttl: f64) -> usize {
    if lease_keys.is_empty() && ticket_keys.is_empty() {
        return 0;
    }
    update_shared(
        path,
        false,
        |payload, _now, _ttl| {
            let mut dropped = 0;
            if let Some(leases) = payload.get_mut("leases").and_then(Value::as_object_mut) {
                for key in lease_keys {
                    dropped += usize::from(leases.remove(key).is_some());
                }
            }
            if let Some(waiters) = payload.get_mut("waiters").and_then(Value::as_object_mut) {
                for key in ticket_keys {
                    waiters.remove(key);
                }
            }
            dropped
        },
        ttl,
    )
    .unwrap_or(0)
}

#[allow(dead_code)]
pub(crate) fn counts(path: &Path) -> Option<HashMap<String, usize>> {
    let ttl = lease_seconds(path.parent());
    update_shared(
        path,
        true,
        |payload, _now, _ttl| {
            let mut counted = HashMap::new();
            if let Some(leases) = payload.get("leases").and_then(Value::as_object) {
                for state in leases.values() {
                    if let Some(deployment) = state["deployment"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                    {
                        *counted.entry(deployment.to_owned()).or_default() += 1;
                    }
                }
            }
            counted
        },
        ttl,
    )
}

#[allow(dead_code)]
pub(crate) fn waiting_count(path: &Path, deployment: &str) -> Option<usize> {
    let ttl = lease_seconds(path.parent());
    update_shared(
        path,
        true,
        |payload, _now, _ttl| {
            payload
                .get("waiters")
                .and_then(Value::as_object)
                .map(|waiters| {
                    waiters
                        .values()
                        .filter(|state| state["deployment"].as_str() == Some(deployment))
                        .count()
                })
                .unwrap_or_default()
        },
        ttl,
    )
}

pub(crate) fn reset_leases(path: &Path) -> usize {
    let ttl = lease_seconds(path.parent());
    update_shared(
        path,
        false,
        |payload, _now, _ttl| {
            let dropped = payload
                .get("leases")
                .and_then(Value::as_object)
                .map_or(0, |leases| leases.len());
            payload.insert("leases".into(), json!({}));
            payload.insert("waiters".into(), json!({}));
            dropped
        },
        ttl,
    )
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn in_herited_waiter_holds_its_place_when_a_slot_frees() {
        let slots = Arc::new(Slots::new(Some(1)));
        let first = slots.try_acquire_owned().unwrap();
        let waiter = {
            let slots = slots.clone();
            tokio::spawn(async move { slots.acquire_owned().await.unwrap() })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(slots.try_acquire_owned().is_none());
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        drop(second);
        assert!(slots.try_acquire_owned().is_some());
    }

    #[tokio::test]
    async fn a_cancelled_waiter_does_not_block_the_next_ticket() {
        let slots = Arc::new(Slots::new(Some(1)));
        let first = slots.try_acquire_owned().unwrap();
        let cancelled = {
            let slots = slots.clone();
            tokio::spawn(async move { slots.acquire_owned().await.unwrap() })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancelled.abort();
        let _ = cancelled.await;
        let next = {
            let slots = slots.clone();
            tokio::spawn(async move { slots.acquire_owned().await.unwrap() })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(first);
        let permit = tokio::time::timeout(Duration::from_secs(1), next)
            .await
            .unwrap()
            .unwrap();
        drop(permit);
    }

    #[test]
    fn shared_slots_use_one_lease_document_across_instances() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deployment-concurrency.json");
        let first = Arc::new(Slots::new(Some(1)));
        let second = Arc::new(Slots::new(Some(1)));
        first.configure_shared("id:route-a", path.clone(), 300.0);
        second.configure_shared("id:route-a", path.clone(), 300.0);

        let permit = first.try_acquire_owned().unwrap();
        assert!(second.try_acquire_owned().is_none());
        assert_eq!(counts(&path).unwrap().get("id:route-a"), Some(&1));
        let stored = crate::runtime_store::read_document(&path).unwrap();
        assert_eq!(stored["schema_version"], 1);
        let lease = stored["leases"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap();
        assert_eq!(lease["deployment"], "id:route-a");
        assert_eq!(lease["pid"], std::process::id() as i64);
        assert!(lease["claimed_at"].as_f64().unwrap() > 0.0);

        drop(permit);
        let second_permit = second.try_acquire_owned().unwrap();
        assert_eq!(counts(&path).unwrap().get("id:route-a"), Some(&1));
        drop(second_permit);
    }

    #[test]
    fn shared_waiters_are_ordered_and_removed_when_claimed_or_released() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deployment-concurrency.json");
        let now = epoch();
        assert!(queue_shared(
            &path,
            "turn-old",
            "id:route-a",
            now - 60.0,
            300.0
        ));
        assert_eq!(waiting_count(&path, "id:route-a"), Some(1));
        assert!(!claim_shared(
            &path,
            "id:route-a|turn-new",
            "id:route-a",
            1,
            Some(now),
            Some("turn-new"),
            300.0,
        ));
        assert!(claim_shared(
            &path,
            "id:route-a|turn-old",
            "id:route-a",
            1,
            Some(now - 60.0),
            Some("turn-old"),
            300.0,
        ));
        assert_eq!(waiting_count(&path, "id:route-a"), Some(0));
        assert_eq!(counts(&path).unwrap().get("id:route-a"), Some(&1));

        assert!(queue_shared(
            &path,
            "turn-abandoned",
            "id:route-a",
            now,
            300.0
        ));
        assert_eq!(
            release_shared(&path, &[], &["turn-abandoned".into()], 300.0),
            0
        );
        assert_eq!(waiting_count(&path, "id:route-a"), Some(0));
    }

    #[test]
    fn dead_or_expired_leases_stop_counting_and_reset_clears_waiters() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deployment-concurrency.json");
        let mut dead = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let dead_pid = dead.id() as i64;
        assert!(dead.wait().unwrap().success());
        let now = epoch();
        crate::runtime_store::update_document(&path, |document| {
            document.insert(
                "leases".into(),
                json!({
                    "dead": {"deployment": "id:route-a", "claimed_at": now, "pid": dead_pid},
                    "expired": {"deployment": "id:route-a", "claimed_at": now - 10_000.0, "pid": std::process::id()},
                }),
            );
            document.insert("waiters".into(), json!({}));
        })
        .unwrap();
        assert_eq!(counts(&path).unwrap().get("id:route-a"), None);
        assert!(claim_shared(
            &path,
            "id:route-a|live",
            "id:route-a",
            1,
            None,
            None,
            300.0,
        ));
        assert!(queue_shared(&path, "turn", "id:route-a", now, 300.0));
        assert_eq!(reset_leases(&path), 1);
        assert_eq!(waiting_count(&path, "id:route-a"), Some(0));
        assert!(counts(&path).unwrap().is_empty());
    }
}
