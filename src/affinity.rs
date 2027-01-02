use crate::launcher_settings::SESSION_DEPLOYMENT_AFFINITY_FILE_ENV as FILE;
use crate::runtime::Runtime;
use axum::http::HeaderMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const ENABLED: &str = "YOUNG_ROUTER_SESSION_DEPLOYMENT_AFFINITY";
const CACHE_GUARD_ENABLED: &str = "YOUNG_ROUTER_CACHE_ANOMALY_GUARD_ENABLED";
const TTL: f64 = 7.0 * 24.0 * 3600.0;
const CACHE_SUSPECT_SECONDS: f64 = 5.0 * 60.0;
const CACHE_BASELINE_SECONDS: f64 = 10.0 * 60.0;
const CACHE_MIN_INPUT: u64 = 20_000;
const CACHE_MIN_EXPECTED: f64 = 4_000.0;
const LIMIT: usize = 512;
const FRAGMENTS: &[&str] = &["session_id", "thread_id", "conversation_id", "chat_id"];

#[derive(Clone, Default)]
struct Entry {
    deployment_id: String,
    route_key: String,
    updated_at: f64,
    rejected_by_deployment: HashMap<String, Vec<String>>,
    tool_replay: HashMap<String, HashMap<String, ToolReplay>>,
    upstream_cache_keys: HashMap<String, UpstreamCacheKey>,
    cache_health: HashMap<String, CacheHealth>,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct CacheHealth {
    expected_ratio: f64,
    last_warm_at: f64,
    warm_streak: u8,
    suspect_until: f64,
    recovery_streak: u8,
}

impl CacheHealth {
    fn observe(&mut self, input: u64, cached: u64, at: f64) {
        if input < CACHE_MIN_INPUT {
            return;
        }
        let ratio = cached.min(input) as f64 / input as f64;
        let expected = self.expected_ratio * input as f64;
        if self.suspect_until > at {
            if expected >= CACHE_MIN_EXPECTED && cached as f64 >= expected * 0.60 {
                self.recovery_streak = self.recovery_streak.saturating_add(1);
                if self.recovery_streak >= 2 {
                    self.suspect_until = 0.0;
                    self.recovery_streak = 0;
                    self.warm_streak = 2;
                    self.expected_ratio = ratio;
                    self.last_warm_at = at;
                }
            } else {
                self.recovery_streak = 0;
            }
            return;
        }
        if ratio >= 0.35 {
            self.warm_streak = self.warm_streak.saturating_add(1).min(2);
            self.last_warm_at = at;
            self.expected_ratio = if self.warm_streak <= 1 {
                ratio
            } else {
                self.expected_ratio * 0.75 + ratio * 0.25
            };
        } else if self.warm_streak >= 2
            && at - self.last_warm_at <= CACHE_BASELINE_SECONDS
            && expected >= CACHE_MIN_EXPECTED
            && (cached as f64) < expected * 0.20
        {
            self.suspect_until = at + CACHE_SUSPECT_SECONDS;
            self.recovery_streak = 0;
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct UpstreamCacheKey {
    original: String,
    replacement: String,
}

pub(crate) const MIN_TOOL_CALLS: usize = 100;
const TOOL_BATCH: usize = 16;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct ToolReplay {
    first: String,
    last: String,
    count: usize,
    cached: u64,
    streak: usize,
    cutoff: usize,
}

pub(crate) struct ToolHistory {
    pub thread: String,
    pub calls: Vec<String>,
}

pub(crate) fn tool_cache_sample(usage: &Value) -> Option<u64> {
    let input = usage["input_tokens"].as_u64()?;
    let cached = usage["input_tokens_details"]["cached_tokens"].as_u64()?;
    Some(if cached.saturating_mul(4) < input {
        cached
    } else {
        0
    })
}

impl ToolReplay {
    fn matches(&self, calls: &[String]) -> bool {
        self.count > 0
            && calls.first() == Some(&self.first)
            && calls.get(self.count - 1) == Some(&self.last)
    }

    fn observe(&mut self, calls: &[String], cached: u64) {
        if calls.first() == Some(&self.first) && self.count >= calls.len() {
            return;
        }
        if !self.matches(calls) {
            *self = Self::default();
        }
        self.streak = if cached == 0 {
            0
        } else if self.cached != 0 && self.cached.abs_diff(cached) <= 128 {
            self.streak + 1
        } else {
            1
        };
        // Keep 16–31 calls native. Don't move the boundary on a cold refill.
        if self.streak >= 3 && calls.len().saturating_sub(self.cutoff) >= MIN_TOOL_CALLS {
            self.cutoff = (calls.len() / TOOL_BATCH - 1) * TOOL_BATCH;
            self.streak = 0;
        }
        self.first.clone_from(&calls[0]);
        self.last.clone_from(&calls[calls.len() - 1]);
        self.count = calls.len();
        self.cached = cached;
    }
}

pub(crate) struct Store {
    path: PathBuf,
    lock: Mutex<()>,
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn key(session: &str, model: &str) -> String {
    format!("session={session} model={model}")
}

fn normal(value: &str) -> String {
    let mut result = String::new();
    let mut separator = false;
    for character in value.trim().to_ascii_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !result.is_empty() {
                result.push('_');
            }
            result.push(character);
            separator = false;
        } else {
            separator = true;
        }
    }
    result
}

fn session_in_value(value: &Value, depth: usize) -> Option<String> {
    if depth > 6 {
        return None;
    }
    match value {
        Value::Object(values) => {
            for (name, nested) in values {
                let name = normal(name);
                if FRAGMENTS.iter().any(|fragment| name.contains(fragment))
                    && let Some(found) = nested
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                {
                    return Some(found.to_owned());
                }
                if (nested.is_object() || nested.is_array())
                    && let Some(found) = session_in_value(nested, depth + 1)
                {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(values) => values
            .iter()
            .take(20)
            .filter(|value| value.is_object() || value.is_array())
            .find_map(|value| session_in_value(value, depth + 1)),
        _ => None,
    }
}

fn cache_key_value(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        }
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

/// Pi and other Responses clients use their upstream prompt-cache namespace as
/// the conversation identifier when they omit session headers.
pub(crate) fn prompt_cache_key(body: &Value) -> Option<String> {
    [body, &body["extra_body"], &body["litellm_params"]]
        .into_iter()
        .find_map(|container| cache_key_value(&container["prompt_cache_key"]))
}

/// The stream hedge sends the same replay to a second deployment. A named
/// prompt cache must not race onto a cold account.
pub(crate) fn has_prompt_cache_key(body: &Value) -> bool {
    request_prompt_cache_key(body).is_some()
}

pub(crate) fn request_prompt_cache_key(body: &Value) -> Option<&str> {
    [body, &body["extra_body"], &body["litellm_params"]]
        .into_iter()
        .find_map(|container| {
            container["prompt_cache_key"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
        })
}

/// Provide an upstream cache namespace for native Responses clients that omit
/// one. Prefer the caller's session id; otherwise identify the conversation by
/// its stable initial input and tool definitions so appended turns keep the
/// same key without sharing it across unrelated prompts.
pub(crate) fn derived_prompt_cache_key(
    body: &Value,
    model: &str,
    session: Option<&str>,
) -> Option<String> {
    let input = body.get("input")?.as_array()?;
    if input.is_empty() {
        return None;
    }

    let mut hash = Sha256::new();
    hash.update(b"young-router-prompt-cache-v1\0");
    for value in [model.as_bytes(), session.unwrap_or("").as_bytes()] {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value);
    }
    if session.is_none() {
        if let Some(tools) = body.get("tools").filter(|value| !value.is_null()) {
            let bytes = serde_json::to_vec(tools).ok()?;
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        let mut stable_prefix = Vec::new();
        for item in input {
            let role = item["role"].as_str().unwrap_or("");
            if matches!(role, "system" | "developer") {
                stable_prefix.push(item);
                continue;
            }
            if role == "user" {
                stable_prefix.push(item);
            } else if stable_prefix.is_empty() {
                stable_prefix.push(item);
            }
            break;
        }
        for value in stable_prefix {
            let bytes = serde_json::to_vec(value).ok()?;
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
    }
    let digest = format!("{:x}", hash.finalize());
    Some(format!("yrpc_{}", &digest[..48]))
}

pub(crate) fn reasoning_ids(items: Option<&Vec<Value>>) -> Vec<String> {
    items
        .into_iter()
        .flatten()
        .filter_map(crate::responses_request::signed_reasoning_id)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn session_id(headers: &HeaderMap, body: &Value) -> Option<String> {
    for (name, value) in headers {
        let name = normal(name.as_str());
        if FRAGMENTS.iter().any(|fragment| name.contains(fragment))
            && let Some(found) = value
                .to_str()
                .ok()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            return Some(found.to_owned());
        }
    }
    session_in_value(body, 0).or_else(|| prompt_cache_key(body))
}

pub(crate) fn enabled(settings: &Runtime) -> bool {
    settings
        .get(ENABLED)
        .or_else(|| std::env::var(ENABLED).ok())
        .is_none_or(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no" | "disabled"
            )
        })
}

fn decode_values(values: Map<String, Value>) -> HashMap<String, Entry> {
    values
        .into_iter()
        .filter_map(|(key, value)| {
            let deployment_id = value["deployment_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let mut rejected_by_deployment: HashMap<String, Vec<String>> =
                value["rejected_by_deployment"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(deployment, ids)| {
                        (
                            deployment.clone(),
                            ids.as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect(),
                        )
                    })
                    .collect();
            if let Some(ids) = value["rejected_reasoning"].as_array()
                && !deployment_id.is_empty()
                && !ids.is_empty()
            {
                rejected_by_deployment
                    .entry(deployment_id.clone())
                    .or_insert_with(|| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    });
            }
            let tool_replay: HashMap<String, HashMap<String, ToolReplay>> = value
                .get("tool_replay")
                .and_then(|replay| serde_json::from_value(replay.clone()).ok())
                .unwrap_or_default();
            let upstream_cache_keys: HashMap<String, UpstreamCacheKey> = value
                .get("upstream_cache_keys")
                .and_then(|keys| serde_json::from_value(keys.clone()).ok())
                .unwrap_or_default();
            let cache_health: HashMap<String, CacheHealth> = value
                .get("cache_health")
                .and_then(|health| serde_json::from_value(health.clone()).ok())
                .unwrap_or_default();
            if deployment_id.is_empty()
                && rejected_by_deployment.is_empty()
                && tool_replay.is_empty()
                && upstream_cache_keys.is_empty()
                && cache_health.is_empty()
            {
                return None;
            }
            let updated_at = value["updated_at"]
                .as_f64()
                .or_else(|| value["updated_at"].as_str()?.parse().ok())
                .unwrap_or_default();
            Some((
                key,
                Entry {
                    deployment_id,
                    route_key: value["route_key"].as_str().unwrap_or_default().to_owned(),
                    updated_at,
                    rejected_by_deployment,
                    tool_replay,
                    upstream_cache_keys,
                    cache_health,
                },
            ))
        })
        .collect()
}

#[cfg(test)]
fn decode(raw: &str) -> HashMap<String, Entry> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .map(decode_values)
        .unwrap_or_default()
}

fn prune(mut entries: HashMap<String, Entry>, at: f64) -> HashMap<String, Entry> {
    entries.retain(|_, entry| entry.updated_at.is_finite() && at - entry.updated_at <= TTL);
    if entries.len() > LIMIT {
        let mut rows: Vec<_> = entries.into_iter().collect();
        rows.sort_by(|a, b| b.1.updated_at.total_cmp(&a.1.updated_at));
        rows.truncate(LIMIT);
        entries = rows.into_iter().collect();
    }
    entries
}

fn encode_values(entries: HashMap<String, Entry>) -> Map<String, Value> {
    let mut values = Map::new();
    for (key, entry) in entries {
        let mut value = serde_json::json!({"updated_at": entry.updated_at});
        if !entry.deployment_id.is_empty() {
            value["deployment_id"] = entry.deployment_id.into();
            value["route_key"] = entry.route_key.into();
        }
        if !entry.rejected_by_deployment.is_empty() {
            value["rejected_by_deployment"] = serde_json::json!(entry.rejected_by_deployment);
        }
        if !entry.tool_replay.is_empty() {
            value["tool_replay"] = serde_json::json!(entry.tool_replay);
        }
        if !entry.upstream_cache_keys.is_empty() {
            value["upstream_cache_keys"] = serde_json::json!(entry.upstream_cache_keys);
        }
        if !entry.cache_health.is_empty() {
            value["cache_health"] = serde_json::json!(entry.cache_health);
        }
        values.insert(key, value);
    }
    values
}

#[cfg(test)]
fn encode(entries: HashMap<String, Entry>) -> String {
    Value::Object(encode_values(entries)).to_string()
}

impl Store {
    pub(crate) fn open(runtime: &Path) -> Self {
        let raw = std::env::var_os(FILE)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime.join("session-deployment-affinity.json"));
        let path = if raw.is_absolute() {
            raw
        } else {
            runtime.join(raw)
        };
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    fn read(&self) -> HashMap<String, Entry> {
        crate::runtime_store::read_document(&self.path)
            .map(decode_values)
            .unwrap_or_default()
    }

    pub(crate) fn lookup(
        &self,
        settings: &Runtime,
        session: Option<&str>,
        model: &str,
    ) -> Option<String> {
        let session = session?;
        if !enabled(settings) {
            return None;
        }
        let _guard = self.lock.lock().unwrap();
        let entries = prune(self.read(), now());
        entries
            .get(&key(session, model))
            .map(|entry| entry.deployment_id.clone())
            .filter(|id| !id.is_empty())
    }

    pub(crate) fn prefer_cache_healthy<'a>(
        &self,
        settings: &Runtime,
        routes: Vec<&'a crate::config::Route>,
        session: Option<&str>,
        model: &str,
    ) -> Vec<&'a crate::config::Route> {
        if settings
            .get(CACHE_GUARD_ENABLED)
            .is_some_and(|value| value != "1")
        {
            return routes;
        }
        let Some(session) = session else {
            return routes;
        };
        let Some(min_order) = routes
            .iter()
            .map(|route| route.order)
            .min_by(f64::total_cmp)
        else {
            return routes;
        };
        let _guard = self.lock.lock().unwrap();
        let entries = prune(self.read(), now());
        let Some(entry) = entries.get(&key(session, model)) else {
            return routes;
        };
        let at = now();
        let has_warm_healthy = routes.iter().any(|route| {
            route.order == min_order
                && entry
                    .cache_health
                    .get(&route.id)
                    .is_some_and(|health| health.warm_streak >= 2 && health.suspect_until <= at)
        });
        if !has_warm_healthy {
            return routes;
        }
        let mut warm = Vec::new();
        let mut unknown = Vec::new();
        let mut suspect = Vec::new();
        let mut other_tiers = Vec::new();
        for route in routes {
            if route.order != min_order {
                other_tiers.push(route);
                continue;
            }
            match entry.cache_health.get(&route.id) {
                Some(health) if health.warm_streak >= 2 && health.suspect_until > at => {
                    suspect.push(route);
                }
                Some(health) if health.warm_streak >= 2 => warm.push(route),
                _ => unknown.push(route),
            }
        }
        warm.into_iter()
            .chain(unknown)
            .chain(suspect)
            .chain(other_tiers)
            .collect()
    }

    pub(crate) fn observe_cache_usage(
        &self,
        settings: &Runtime,
        session: Option<&str>,
        model: &str,
        deployment_id: &str,
        usage: &Value,
    ) {
        if settings
            .get(CACHE_GUARD_ENABLED)
            .is_some_and(|value| value != "1")
        {
            return;
        }
        let (Some(session), Some(input), Some(cached)) = (
            session,
            usage["input_tokens"].as_u64(),
            usage["cache_read_tokens"].as_u64(),
        ) else {
            return;
        };
        let at = now();
        let _guard = self.lock.lock().unwrap();
        let _ = crate::runtime_store::update_document(&self.path, |payload| {
            let mut entries = prune(decode_values(payload.clone()), at);
            let entry = entries.entry(key(session, model)).or_default();
            entry.updated_at = at;
            entry
                .cache_health
                .entry(deployment_id.to_owned())
                .or_default()
                .observe(input, cached, at);
            *payload = encode_values(prune(entries, at));
        });
    }

    /// Signed reasoning ids removed by this deployment for the session/model.
    pub(crate) fn rejected_reasoning(
        &self,
        settings: &Runtime,
        session: Option<&str>,
        model: &str,
        deployment_id: &str,
    ) -> HashSet<String> {
        let Some(session) = session else {
            return HashSet::new();
        };
        if !enabled(settings) {
            return HashSet::new();
        }
        let _guard = self.lock.lock().unwrap();
        let entries = prune(self.read(), now());
        entries
            .get(&key(session, model))
            .and_then(|entry| entry.rejected_by_deployment.get(deployment_id))
            .map(|ids| ids.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn tool_cutoff(
        &self,
        session: Option<&str>,
        model: &str,
        deployment: &str,
        history: &ToolHistory,
    ) -> Option<usize> {
        let session = session?;
        let _guard = self.lock.lock().unwrap();
        let entries = prune(self.read(), now());
        let state = entries
            .get(&key(session, model))?
            .tool_replay
            .get(deployment)?
            .get(&history.thread)?;
        (state.cutoff > 0 && state.matches(&history.calls)).then_some(state.cutoff)
    }

    pub(crate) fn upstream_cache_key(
        &self,
        session: &str,
        model: &str,
        deployment: &str,
        original: &str,
    ) -> Option<String> {
        let _guard = self.lock.lock().unwrap();
        let entries = prune(self.read(), now());
        entries
            .get(&key(session, model))?
            .upstream_cache_keys
            .get(deployment)
            .filter(|key| key.original == original)
            .map(|key| key.replacement.clone())
    }

    pub(crate) fn renew_upstream_cache_key(
        &self,
        session: &str,
        model: &str,
        deployment: &str,
        original: &str,
        attempted: &str,
    ) -> Result<String, String> {
        let at = now();
        let _guard = self.lock.lock().unwrap();
        crate::runtime_store::update_document(&self.path, |payload| {
            let mut entries = prune(decode_values(payload.clone()), at);
            let entry = entries.entry(key(session, model)).or_default();
            // Concurrent refusals share the first renewal for the failed key.
            let state = entry
                .upstream_cache_keys
                .entry(deployment.to_owned())
                .or_insert_with(|| UpstreamCacheKey {
                    original: original.to_owned(),
                    replacement: attempted.to_owned(),
                });
            if state.original != original || state.replacement == attempted {
                *state = UpstreamCacheKey {
                    original: original.to_owned(),
                    replacement: uuid::Uuid::new_v4().to_string(),
                };
            }
            let replacement = state.replacement.clone();
            entry.updated_at = at;
            *payload = encode_values(prune(entries, at));
            replacement
        })
    }

    pub(crate) fn record(
        &self,
        settings: &Runtime,
        session: Option<&str>,
        model: &str,
        deployment_id: &str,
        route_key: &str,
        rejected: &[&str],
    ) {
        self.record_with_usage(
            settings,
            session,
            model,
            deployment_id,
            route_key,
            rejected,
            None,
        );
    }

    pub(crate) fn record_with_usage(
        &self,
        settings: &Runtime,
        session: Option<&str>,
        model: &str,
        deployment_id: &str,
        route_key: &str,
        rejected: &[&str],
        sample: Option<(&ToolHistory, u64)>,
    ) {
        let Some(session) = session else {
            return;
        };
        if !enabled(settings) {
            return;
        }
        let at = now();
        let _guard = self.lock.lock().unwrap();
        let _ = crate::runtime_store::update_document(&self.path, |payload| {
            let mut entries = prune(decode_values(payload.clone()), at);
            let entry_key = key(session, model);
            // Either the success callback or the terminal event can arrive first.
            let entry = entries.entry(entry_key).or_default();
            entry.deployment_id = deployment_id.to_owned();
            entry.route_key = route_key.to_owned();
            entry.updated_at = at;
            let rejected_by_deployment = &mut entry.rejected_by_deployment;
            if !rejected.is_empty() {
                let prior = rejected_by_deployment
                    .remove(deployment_id)
                    .unwrap_or_default();
                rejected_by_deployment
                    .insert(deployment_id.to_owned(), merge_rejected(prior, rejected));
            }
            if let Some((history, cached)) = sample {
                entry
                    .tool_replay
                    .entry(deployment_id.to_owned())
                    .or_default()
                    .entry(history.thread.clone())
                    .or_default()
                    .observe(&history.calls, cached);
            }
            *payload = encode_values(prune(entries, at));
        });
    }

    pub(crate) fn clear(
        &self,
        settings: &Runtime,
        session: Option<&str>,
        model: &str,
        deployment_id: &str,
    ) {
        let Some(session) = session else {
            return;
        };
        if !enabled(settings) {
            return;
        }
        let at = now();
        let _guard = self.lock.lock().unwrap();
        let _ = crate::runtime_store::update_document(&self.path, |payload| {
            let mut entries = prune(decode_values(payload.clone()), at);
            let entry_key = key(session, model);
            let Some(entry) = entries
                .get_mut(&entry_key)
                .filter(|entry| entry.deployment_id == deployment_id)
            else {
                return;
            };
            if entry.rejected_by_deployment.is_empty()
                && entry.tool_replay.is_empty()
                && entry.upstream_cache_keys.is_empty()
                && entry.cache_health.is_empty()
            {
                entries.remove(&entry_key);
            } else {
                entry.deployment_id.clear();
                entry.route_key.clear();
            }
            *payload = encode_values(prune(entries, at));
        });
    }
}

fn merge_rejected(prior: Vec<String>, rejected: &[&str]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids: Vec<_> = prior
        .into_iter()
        .chain(rejected.iter().copied().map(str::to_owned))
        .filter(|id| seen.insert(id.clone()))
        .collect();
    ids.drain(..ids.len().saturating_sub(512));
    ids
}

pub(crate) fn rejected_ids<'a>(replayed: &'a [String], response: &Value) -> Vec<&'a str> {
    let Some(changes) = response["input_transformations"].as_array() else {
        return Vec::new();
    };
    let removed: HashSet<_> = changes
        .iter()
        .filter(|change| {
            change["type"] == "reasoning"
                && change["action"] == "removed"
                && matches!(
                    change["reason"].as_str(),
                    Some("organization_mismatch" | "end_user_mismatch" | "prefix_mismatch")
                )
        })
        .filter_map(|change| change["id"].as_str())
        .collect();
    replayed
        .iter()
        .map(String::as_str)
        .filter(|id| removed.contains(id))
        .collect()
}

pub(crate) fn prefer<'a>(
    mut routes: Vec<&'a crate::config::Route>,
    sticky: Option<&str>,
) -> Vec<&'a crate::config::Route> {
    let Some(sticky) = sticky else { return routes };
    let Some(selected_order) = routes
        .iter()
        .map(|route| route.order)
        .min_by(f64::total_cmp)
    else {
        return routes;
    };
    // Constraints have already filtered these candidates. Affinity changes
    // preference within the lowest dispatch tier, never eligibility or retries.
    if let Some(index) = routes
        .iter()
        .position(|route| route.id == sticky && route.order == selected_order)
    {
        routes[..=index].rotate_right(1);
    }
    routes
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    #[test]
    fn reads_the_first_session_like_header_or_body_value() {
        let mut headers = HeaderMap::new();
        headers.insert("x-thread-id", HeaderValue::from_static("thread-1"));
        assert_eq!(
            session_id(&headers, &json!({"metadata":{"conversation_id":"other"}})),
            Some("thread-1".into())
        );
        assert_eq!(
            session_id(
                &HeaderMap::new(),
                &json!({"metadata":{"sessionId":"nested"}})
            ),
            None
        );
        assert_eq!(
            session_id(
                &HeaderMap::new(),
                &json!({"metadata":{"thread_id":"thread-2"}})
            ),
            Some("thread-2".into())
        );
        assert_eq!(
            session_id(
                &HeaderMap::new(),
                &json!({"prompt_cache_key":"pi-thread-1"})
            ),
            Some("pi-thread-1".into())
        );
        assert_eq!(
            session_id(
                &HeaderMap::new(),
                &json!({"extra_body":{"prompt_cache_key":42}})
            ),
            Some("42".into())
        );
        let mut headers = HeaderMap::new();
        headers.insert("session_id", HeaderValue::from_static("explicit"));
        assert_eq!(
            session_id(
                &headers,
                &json!({"prompt_cache_key":"ignored-when-explicit-session-exists"})
            ),
            Some("explicit".into())
        );
    }

    #[test]
    fn derived_prompt_cache_key_stays_stable_as_responses_turns_append() {
        let first = json!({
            "model":"gpt-6.3-astra",
            "tools":[{"type":"function","name":"lookup"}],
            "input":[
                {"role":"developer","content":"stable agent instructions"},
                {"role":"user","content":"initial question"}
            ]
        });
        let mut follow_up = first.clone();
        follow_up["input"] = json!([
            {"role":"developer","content":"stable agent instructions"},
            {"role":"user","content":"initial question"},
            {"type":"function_call","name":"lookup","arguments":"{}"},
            {"type":"function_call_output","output":"result"},
            {"role":"user","content":"follow-up"}
        ]);
        let key = derived_prompt_cache_key(&first, "gpt-6.3-astra", None).unwrap();
        assert_eq!(
            key,
            derived_prompt_cache_key(&follow_up, "gpt-6.3-astra", None).unwrap()
        );
        let single_turn = json!({
            "input":[{"role":"user","content":"first turn"}]
        });
        let later_turn = json!({
            "input":[
                {"role":"user","content":"first turn"},
                {"role":"assistant","content":"answer"},
                {"role":"user","content":"second turn"}
            ]
        });
        assert_eq!(
            derived_prompt_cache_key(&single_turn, "gpt-6.3-astra", None),
            derived_prompt_cache_key(&later_turn, "gpt-6.3-astra", None)
        );
        assert!(key.starts_with("yrpc_"));
        assert!(key.len() <= 64);

        let other_session =
            derived_prompt_cache_key(&first, "gpt-6.3-astra", Some("session-b")).unwrap();
        let session_a =
            derived_prompt_cache_key(&first, "gpt-6.3-astra", Some("session-a")).unwrap();
        assert_ne!(session_a, other_session);
        assert_ne!(
            key,
            derived_prompt_cache_key(&first, "gpt-6.3-astra(pro)", None).unwrap()
        );
    }

    #[test]
    fn prunes_stale_entries_and_caps_the_table() {
        let at = 10_000.0;
        let mut entries = HashMap::new();
        entries.insert(
            "old".into(),
            Entry {
                deployment_id: "old".into(),
                route_key: String::new(),
                updated_at: at - TTL - 1.0,
                rejected_by_deployment: HashMap::new(),
                tool_replay: HashMap::new(),
                upstream_cache_keys: HashMap::new(),
                cache_health: HashMap::new(),
            },
        );
        entries.insert(
            "fresh".into(),
            Entry {
                deployment_id: "fresh".into(),
                route_key: String::new(),
                updated_at: at,
                rejected_by_deployment: HashMap::new(),
                tool_replay: HashMap::new(),
                upstream_cache_keys: HashMap::new(),
                cache_health: HashMap::new(),
            },
        );
        assert_eq!(prune(entries, at).keys().collect::<Vec<_>>(), ["fresh"]);
    }

    #[test]
    fn cache_health_requires_warm_baseline_detects_drop_and_recovers() {
        let mut health = CacheHealth::default();
        health.observe(100_000, 80_000, 10.0);
        assert_eq!(health.warm_streak, 1);
        assert_eq!(health.suspect_until, 0.0);
        health.observe(102_000, 81_600, 20.0);
        assert_eq!(health.warm_streak, 2);
        health.observe(101_000, 0, 30.0);
        assert_eq!(health.suspect_until, 30.0 + CACHE_SUSPECT_SECONDS);
        health.observe(100_000, 80_000, 40.0);
        assert!(health.suspect_until > 40.0);
        health.observe(100_000, 80_000, 50.0);
        assert_eq!(health.suspect_until, 0.0);
        assert_eq!(health.warm_streak, 2);
    }

    #[test]
    fn cache_health_ignores_small_or_non_anomalous_requests() {
        let mut health = CacheHealth::default();
        health.observe(19_999, 0, 10.0);
        assert_eq!(health.warm_streak, 0);
        health.observe(100_000, 80_000, 20.0);
        health.observe(100_000, 80_000, 30.0);
        health.observe(100_000, 30_000, 40.0);
        assert_eq!(health.suspect_until, 0.0);
    }

    #[test]
    fn cache_health_does_not_flag_a_cold_request_after_idle_expiry() {
        let mut health = CacheHealth::default();
        health.observe(100_000, 80_000, 10.0);
        health.observe(100_000, 80_000, 20.0);
        health.observe(100_000, 0, 20.0 + CACHE_BASELINE_SECONDS + 1.0);
        assert_eq!(health.suspect_until, 0.0);
    }

    #[test]
    fn suspected_cache_route_moves_behind_a_known_warm_peer() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let store = Store::open(dir.path());
        for deployment in ["bad", "warm"] {
            store.observe_cache_usage(
                &settings,
                Some("session"),
                "model",
                deployment,
                &serde_json::json!({"input_tokens":100_000,"cache_read_tokens":80_000}),
            );
            store.observe_cache_usage(
                &settings,
                Some("session"),
                "model",
                deployment,
                &serde_json::json!({"input_tokens":100_000,"cache_read_tokens":80_000}),
            );
        }
        store.observe_cache_usage(
            &settings,
            Some("session"),
            "model",
            "bad",
            &serde_json::json!({"input_tokens":100_000,"cache_read_tokens":0}),
        );
        let mut bad = test_route("bad", crate::wire::Wire::Responses);
        let mut warm = test_route("warm", crate::wire::Wire::Responses);
        let mut cold = test_route("cold", crate::wire::Wire::Responses);
        bad.order = 0.0;
        warm.order = 0.0;
        cold.order = 0.0;
        let preferred = store.prefer_cache_healthy(
            &settings,
            vec![&bad, &warm, &cold],
            Some("session"),
            "model",
        );
        assert_eq!(
            preferred
                .iter()
                .map(|route| route.id.as_str())
                .collect::<Vec<_>>(),
            ["warm", "cold", "bad"]
        );
    }

    #[test]
    fn cache_anomaly_guard_is_default_on_and_can_be_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let default_settings = Runtime::open(dir.path()).unwrap();
        assert_eq!(
            default_settings.get(CACHE_GUARD_ENABLED).as_deref(),
            Some("1")
        );
        let path = dir.path().join("runtime-settings.env");
        std::fs::write(&path, format!("{CACHE_GUARD_ENABLED}=0\n")).unwrap();
        let disabled_settings = Runtime::open(dir.path()).unwrap();
        assert_eq!(
            disabled_settings.get(CACHE_GUARD_ENABLED).as_deref(),
            Some("0")
        );
    }

    #[test]
    fn sticky_preference_preserves_candidates_and_stable_peer_order() {
        let mut routes =
            ["a", "b", "c", "fallback", "last"].map(|id| test_route(id, crate::wire::Wire::Chat));
        routes[3].order = 2.;
        routes[4].order = 3.;
        let preferred = prefer(routes.iter().collect(), Some("c"));
        assert_eq!(
            preferred
                .iter()
                .map(|route| route.id.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b", "fallback", "last"]
        );
    }

    #[test]
    fn higher_order_sticky_deployment_never_hides_lowest_order() {
        let mut warm = test_route("warm", crate::wire::Wire::Responses);
        warm.order = 2.;
        warm.retry_order = Some(2.);
        let cheap = test_route("cheap", crate::wire::Wire::Responses);
        let preferred = prefer(vec![&cheap, &warm], Some("warm"));
        assert_eq!(preferred[0].id, "cheap");
        assert_eq!(preferred.len(), 2);
    }

    #[test]
    fn preference_uses_actual_order_not_retry_order_defaults_or_precedence() {
        for (cheap_retry_order, warm_retry_order) in [
            (Some(1.), Some(0.5)),
            (Some(2.), Some(0.)),
            (None, Some(0.)),
        ] {
            let mut cheap = test_route("cheap", crate::wire::Wire::Chat);
            cheap.retry_order = cheap_retry_order;
            let mut warm = test_route("warm", crate::wire::Wire::Chat);
            warm.order = 0.5;
            warm.retry_order = warm_retry_order;
            let preferred = prefer(vec![&cheap, &warm], Some("warm"));
            assert_eq!(
                preferred
                    .iter()
                    .map(|route| route.id.as_str())
                    .collect::<Vec<_>>(),
                ["cheap", "warm"]
            );
        }
    }

    #[test]
    fn preference_only_reorders_the_already_filtered_candidates() {
        let mut routes =
            ["peer", "sticky", "fallback"].map(|id| test_route(id, crate::wire::Wire::Responses));
        for route in &mut routes {
            route.order = 2.;
        }
        routes[2].order = 3.;
        let preferred = prefer(routes.iter().collect(), Some("sticky"));
        assert_eq!(
            preferred
                .iter()
                .map(|route| route.id.as_str())
                .collect::<Vec<_>>(),
            ["sticky", "peer", "fallback"]
        );
        for sticky in [None, Some("excluded")] {
            let unchanged = prefer(routes.iter().collect(), sticky);
            assert_eq!(
                unchanged
                    .iter()
                    .map(|route| route.id.as_str())
                    .collect::<Vec<_>>(),
                ["peer", "sticky", "fallback"]
            );
        }
        assert!(prefer(Vec::new(), Some("sticky")).is_empty());
    }

    fn test_route(id: &str, wire: crate::wire::Wire) -> crate::config::Route {
        crate::config::Route {
            id: id.into(),
            name: "m".into(),
            stored_model: "m".into(),
            custom_provider: String::new(),
            upstream: "m".into(),
            gate_model: "m".into(),
            base: "http://127.0.0.1".into(),
            managed_provider: None,
            key: String::new(),
            order: 0.,
            retry_order: Some(0.),
            context: None,
            info: serde_json::json!({}),
            model_mode: None,
            wire,
            fixed: false,
            media: std::sync::atomic::AtomicU8::new(0),
            audio: false,
            slots: std::sync::Arc::new(crate::concurrency::Slots::new(Some(1))),
            state: Default::default(),
            search_rejected_at: Default::default(),
            native_gemini: false,
        }
    }

    #[test]
    fn rejected_ids_match_signed_inputs_in_replay_order() {
        let replay = reasoning_ids(
            json!([
                {"type":"reasoning","id":"rs_2","encrypted_content":"opaque"},
                {"type":"reasoning","id":"unsigned"},
                {"type":"reasoning","id":"rs_1","encrypted_content":"opaque"},
                {"type":"reasoning","id":"unchanged","encrypted_content":"opaque"}
            ])
            .as_array(),
        );
        let response = json!({"input_transformations":[
            {"type":"reasoning","id":"rs_1","action":"removed","reason":"prefix_mismatch"},
            {"type":"reasoning","id":"unsigned","action":"removed","reason":"organization_mismatch"},
            {"type":"reasoning","id":"rs_2","action":"removed","reason":"end_user_mismatch"},
            {"type":"reasoning","id":"unchanged","action":"removed","reason":"other"}
        ]});
        assert_eq!(rejected_ids(&replay, &response), ["rs_2", "rs_1"]);
    }

    #[test]
    fn clearing_affinity_preserves_refusals_and_original_expiry_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            format!("{ENABLED}=1\n"),
        )
        .unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let open = || Store {
            path: dir.path().join("session-deployment-affinity.json"),
            lock: Mutex::new(()),
        };
        let store = open();
        let session = Some("s");
        let entry_key = key("s", "public");
        store.record(&settings, session, "public", "a", "route-a", &["one"]);
        let recorded = store.read()[&entry_key].updated_at;
        store.clear(&settings, session, "public", "a");
        assert_eq!(store.lookup(&settings, session, "public"), None);
        let raw = crate::runtime_store::read_document(&store.path).unwrap();
        let entry = &raw[&entry_key];
        assert!(entry.get("deployment_id").is_none());
        assert!(entry.get("route_key").is_none());
        assert_eq!(entry["updated_at"], recorded);
        assert!(
            store
                .rejected_reasoning(&settings, session, "public", "b")
                .is_empty()
        );
        store.record(&settings, session, "public", "b", "route-b", &["two"]);
        store.record(&settings, session, "public", "a", "route-a", &[]);
        drop(store);
        let reopened = open();
        assert_eq!(
            reopened.lookup(&settings, session, "public").as_deref(),
            Some("a")
        );
        for (route, rejected) in [("a", "one"), ("b", "two")] {
            assert_eq!(
                reopened.rejected_reasoning(&settings, session, "public", route),
                HashSet::from([rejected.to_owned()])
            );
        }
    }

    #[test]
    fn old_single_route_rejections_upgrade_without_leaking_to_a_peer() {
        let decoded = decode(
            r#"{"session=x model=m":{"deployment_id":"dep-a","route_key":"a","updated_at":100,"rejected_reasoning":["old"]}}"#,
        );
        let entry = decoded.get("session=x model=m").unwrap();
        assert_eq!(entry.rejected_by_deployment["dep-a"], ["old"]);
        assert!(!entry.rejected_by_deployment.contains_key("dep-b"));
    }

    #[test]
    fn remapped_rejections_keep_the_most_recent_512_distinct_items() {
        let prior = (0..512).map(|i| format!("r{i}")).collect();
        let merged = merge_rejected(prior, &["r1", "r512", "r512"]);
        assert_eq!(merged.len(), 512);
        assert_eq!(merged[0], "r1");
        assert_eq!(merged[511], "r512");
    }

    #[test]
    fn tool_stalls_match_only_a_growing_branch_and_stable_usage() {
        assert_eq!(
            tool_cache_sample(
                &json!({"input_tokens":100,"input_tokens_details":{"cached_tokens":25}})
            ),
            Some(0)
        );
        assert_eq!(tool_cache_sample(&json!({"input_tokens":100})), None);
        let mut replay = ToolReplay::default();
        let mut calls: Vec<_> = (0..205).map(|n| n.to_string()).collect();
        for (count, cached) in [(100, 8192), (100, 8192), (101, 8321), (102, 8449)] {
            replay.observe(&calls[..count], cached);
        }
        assert_eq!(replay.cutoff, 0);
        replay.observe(&calls[..103], 8449);
        assert_eq!(replay.cutoff, 80);
        assert!(!replay.matches(&calls[..102]));
        assert!(!replay.matches(&calls[1..]));
        calls[102] = "changed".into();
        assert!(!replay.matches(&calls));
        replay.observe(&calls[..104], 8449);
        assert_eq!(replay.cutoff, 0);
        for n in 105..180 {
            replay.observe(&calls[..n], 8449);
        }
        assert_eq!(replay.cutoff, 80);
        replay.observe(&calls[..180], 8449);
        assert_eq!(replay.cutoff, 160);
    }

    #[test]
    fn tool_history_survives_affinity_clear_but_stays_deployment_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let store = Store::open(dir.path());
        let mut history = ToolHistory {
            thread: "thread".into(),
            calls: (0..100).map(|n| n.to_string()).collect(),
        };
        for n in 100..103 {
            store.record_with_usage(
                &settings,
                Some("s"),
                "gpt-6",
                "a",
                "route-a",
                &[],
                Some((&history, 8192)),
            );
            history.calls.push(n.to_string());
        }
        store.clear(&settings, Some("s"), "gpt-6", "a");
        assert_eq!(store.lookup(&settings, Some("s"), "gpt-6"), None);
        assert_eq!(
            store.tool_cutoff(Some("s"), "gpt-6", "a", &history),
            Some(80)
        );
        store.record(&settings, Some("s"), "gpt-6", "b", "route-b", &["rejected"]);
        assert_eq!(store.tool_cutoff(Some("s"), "gpt-6", "b", &history), None);
        assert_eq!(
            store.tool_cutoff(Some("s"), "gpt-6", "a", &history),
            Some(80)
        );
    }

    #[test]
    fn renewed_cache_keys_survive_reopen_and_stay_scoped_to_the_original_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path());
        let first = store
            .renew_upstream_cache_key("s", "m", "a", "original", "original")
            .unwrap();
        assert_ne!(first, "original");
        assert_eq!(
            store
                .renew_upstream_cache_key("s", "m", "a", "original", "original")
                .unwrap(),
            first
        );
        drop(store);
        let store = Store::open(dir.path());
        assert_eq!(
            store.upstream_cache_key("s", "m", "a", "original"),
            Some(first.clone())
        );
        for (session, model, deployment, original) in [
            ("other", "m", "a", "original"),
            ("s", "other", "a", "original"),
            ("s", "m", "b", "original"),
            ("s", "m", "a", "new-key"),
        ] {
            assert_eq!(
                store.upstream_cache_key(session, model, deployment, original),
                None
            );
        }
        let next = store
            .renew_upstream_cache_key("s", "m", "a", "original", &first)
            .unwrap();
        assert_ne!(next, first);
        let settings = Runtime::open(dir.path()).unwrap();
        store.record(&settings, Some("s"), "m", "a", "route-a", &[]);
        store.clear(&settings, Some("s"), "m", "a");
        assert_eq!(
            store.upstream_cache_key("s", "m", "a", "original"),
            Some(next)
        );
    }

    #[test]
    fn legacy_unstable_deployments_are_not_rewritten() {
        let entries = decode(
            r#"{"s":{"deployment_id":"warm","updated_at":1,"unstable_deployments":["warm"],"issued_reasoning":["r"],"replay_refusals":2}}"#,
        );
        let stored: Value = serde_json::from_str(&encode(entries)).unwrap();
        assert_eq!(
            stored["s"],
            json!({"deployment_id":"warm", "updated_at":1.0, "route_key":""})
        );
    }
}
