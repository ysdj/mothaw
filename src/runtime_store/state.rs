//! Shared proxy state documents kept in `runtime-store.db`.
//!
//! These functions mirror the original Python state maps and pruning rules for
//! the deployment state document and the small per-feature documents beside it.
//! Every operation goes through the same SQLite document transaction as
//! `young_router/runtime_store.py`, so Python and Rust can read each other's
//! committed rows without a second format.

use super::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

const RUNTIME_ROOT_ENV: &str = "LITELLM_RUNTIME_ROOT";
const RUNTIME_ROOT_FALLBACK_ENV: &str = "YOUNG_ROUTER_HOME";
const COOLDOWN_FILE_ENV: &str = "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FILE";
const REPLAY_SHORTENING_FILE_ENV: &str = "YOUNG_ROUTER_REPLAY_SHORTENING_FILE";
const ROUTE_RECOVERY_FILE_ENV: &str = "YOUNG_ROUTER_ROUTE_RECOVERY_STATE_FILE";

pub(crate) const PROTOCOL_FALLBACKS: &str = "protocol_fallbacks";
pub(crate) const CLIENT_FINGERPRINT: &str = "client_fingerprint";
pub(crate) const CODEX_COMPACTION_CAPABILITIES: &str = "codex_compaction_capabilities";
pub(crate) const IMAGE_TOOL_UNSUPPORTED: &str = "image_tool_unsupported";
pub(crate) const WEB_SEARCH_TOOL_UNSUPPORTED: &str = "web_search_tool_unsupported";
pub(crate) const REASONING_TEXT_REPLAY: &str = "reasoning_text_replay";
pub(crate) const THINKING_SIGNATURE_REPLAY: &str = "thinking_signature_replay";
pub(crate) const OUTPUT_TOKEN_CAPS: &str = "output_token_caps";
pub(crate) const REASONING_PARAMETERS_COMPAT: &str = "reasoning_parameters_compat";

pub(crate) const REPLAY_SHORTENING_TTL_SECONDS: f64 = 2.0 * 60.0 * 60.0;
pub(crate) const REPLAY_SHORTENING_LIMIT: usize = 2048;
pub(crate) const REPLAY_SHORTENING_VERSION: i64 = 2;
pub(crate) const CHAT_TOOL_LOOP_TTL_SECONDS: f64 = 4.0 * 60.0 * 60.0;
pub(crate) const TRANSPORT_CUT_CORRELATION_WINDOW_SECONDS: f64 = 120.0;
pub(crate) const TRANSPORT_CUT_STRIKES_MAX: usize = 16;
pub(crate) const ITEM_CAP_COOLDOWN_WINDOW_SECONDS: f64 = 300.0;
pub(crate) const HEDGE_LOSS_COOLDOWN_WINDOW_SECONDS: f64 = 300.0;
pub(crate) const COMPACTION_PROBE_LEASE_SECONDS: f64 = 20.0;
pub(crate) const COMPACTION_CAPABILITY_TTL_SECONDS: f64 = 1800.0;
pub(crate) const PROTOCOL_FALLBACK_TTL_SECONDS: f64 = 600.0;
pub(crate) const CLIENT_FINGERPRINT_TTL_SECONDS: f64 = 600.0;
pub(crate) const REASONING_REPLAY_TTL_SECONDS: f64 = 6.0 * 60.0 * 60.0;
pub(crate) const THINKING_SIGNATURE_TTL_SECONDS: f64 = 6.0 * 60.0 * 60.0;
pub(crate) const THINKING_SIGNATURE_DECLINED_TTL_SECONDS: f64 = 15.0 * 60.0;
pub(crate) const IMAGE_TOOL_UNSUPPORTED_TTL_SECONDS: f64 = 600.0;
pub(crate) const WEB_SEARCH_TOOL_UNSUPPORTED_TTL_SECONDS: f64 = 600.0;
pub(crate) const OUTPUT_TOKEN_CAP_TTL_SECONDS: f64 = 1800.0;

fn epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn utc_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn runtime_root() -> Option<PathBuf> {
    if let Some(root) = crate::runtime_paths::configured_install_root() {
        return Some(root);
    }
    for name in [RUNTIME_ROOT_ENV, RUNTIME_ROOT_FALLBACK_ENV] {
        if let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) {
            return Some(expand_user(Path::new(&value)));
        }
    }
    None
}

fn state_path(env: &str, name: &str) -> Option<PathBuf> {
    if let Some(value) = std::env::var_os(env).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(value));
    }
    runtime_root().map(|root| root.join(".litellm-runtime").join(name))
}

pub(crate) fn deployment_cooldown_path() -> Option<PathBuf> {
    state_path(COOLDOWN_FILE_ENV, "deployment-cooldowns.json")
}

pub(crate) fn replay_shortening_path() -> Option<PathBuf> {
    state_path(REPLAY_SHORTENING_FILE_ENV, "replay-shortening.json")
}

pub(crate) fn route_recovery_state_path() -> Option<PathBuf> {
    state_path(ROUTE_RECOVERY_FILE_ENV, "route-recovery-state.json")
}

pub(crate) fn chat_tool_loop_recovery_path() -> Option<PathBuf> {
    runtime_root().map(|root| root.join(".litellm-runtime/chat-tool-loop-recovery.json"))
}

fn finite_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn number_or_zero(value: Option<&Value>) -> f64 {
    value.and_then(finite_number).unwrap_or_default()
}

fn int_or_zero(value: Option<&Value>) -> i64 {
    value
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_f64().filter(|v| v.is_finite()).map(|v| v as i64))
                .or_else(|| value.as_str()?.trim().parse::<i64>().ok())
        })
        .unwrap_or_default()
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn non_empty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
        _ => true,
    }
}

fn sanitize_key(value: &str, limit: usize) -> String {
    static SK: OnceLock<regex::Regex> = OnceLock::new();
    static BEARER: OnceLock<regex::Regex> = OnceLock::new();
    static IMAGE: OnceLock<regex::Regex> = OnceLock::new();
    let clean = SK
        .get_or_init(|| regex::Regex::new(r"sk-[A-Za-z0-9_-]{8,}").unwrap())
        .replace_all(value, "sk-***")
        .into_owned();
    let clean = BEARER
        .get_or_init(|| regex::Regex::new(r"(?i)bearer\s+[A-Za-z0-9._-]{8,}").unwrap())
        .replace_all(&clean, "Bearer ***")
        .into_owned();
    let clean = IMAGE
        .get_or_init(|| regex::Regex::new(r"data:image/[^;,]+;base64,[A-Za-z0-9+/=]+").unwrap())
        .replace_all(&clean, "data:image/...;base64,<redacted>")
        .into_owned();
    clean
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

fn normalize_surface(value: &Value) -> Option<String> {
    let surface = value.as_str()?.trim().to_ascii_lowercase();
    matches!(
        surface.as_str(),
        "openai/responses" | "openai/chat" | "anthropic"
    )
    .then_some(surface)
}

// ---------------------------------------------------------------------------
// Route recovery state

pub(crate) fn upsert_route_recovery_state(
    path: &Path,
    record: &Map<String, Value>,
) -> StoreResult<Option<String>> {
    let key = sanitize_key(
        record
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        240,
    );
    if key.is_empty() {
        return Ok(None);
    }
    let now = utc_iso();
    update_document(path, |payload| {
        let recoveries = payload.entry("recoveries").or_insert_with(|| json!({}));
        if !recoveries.is_object() {
            *recoveries = json!({});
        }
        let recoveries = recoveries.as_object_mut().unwrap();
        let mut merged = recoveries
            .get(&key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (name, value) in record {
            if non_empty(value) {
                merged.insert(name.clone(), value.clone());
            }
        }
        merged.insert("key".into(), key.clone().into());
        let status = merged
            .get("status")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("polling")
            .to_owned();
        merged.insert("status".into(), status.into());
        let existing_started = recoveries
            .get(&key)
            .and_then(|value| value.get("started_at"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let incoming_started = merged
            .get("started_at")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        merged.insert(
            "started_at".into(),
            existing_started
                .or(incoming_started.as_deref())
                .unwrap_or(&now)
                .into(),
        );
        merged.insert("heartbeat_at".into(), now.clone().into());
        merged.insert("updated_at".into(), now.clone().into());
        recoveries.insert(key.clone(), Value::Object(merged));
        payload.insert("updated_at".into(), now.into());
        key.clone()
    })
    .map(Some)
}

pub(crate) fn touch_route_recovery_state(path: &Path, key: &str) -> StoreResult<()> {
    let key = sanitize_key(key, 240);
    if key.is_empty() {
        return Ok(());
    }
    let now = utc_iso();
    update_document(path, |payload| {
        let Some(recoveries) = payload.get_mut("recoveries").and_then(Value::as_object_mut) else {
            return;
        };
        let Some(existing) = recoveries.get_mut(&key).and_then(Value::as_object_mut) else {
            return;
        };
        existing.insert("heartbeat_at".into(), now.clone().into());
        existing.insert("updated_at".into(), now.clone().into());
        if let Some(cooldown_until) = existing.get("cooldown_until").and_then(finite_number) {
            let remaining = (cooldown_until - epoch()).max(0.0);
            existing.insert(
                "cooldown_remaining_seconds".into(),
                round3(remaining).into(),
            );
        }
        payload.insert("updated_at".into(), now.into());
    })
}

pub(crate) fn remove_route_recovery_state(path: &Path, key: &str) -> StoreResult<()> {
    let key = sanitize_key(key, 240);
    if key.is_empty() {
        return Ok(());
    }
    let now = utc_iso();
    update_document(path, |payload| {
        if let Some(recoveries) = payload.get_mut("recoveries").and_then(Value::as_object_mut) {
            recoveries.remove(&key);
        }
        payload.insert("updated_at".into(), now.into());
    })
}

// ---------------------------------------------------------------------------
// Replay shortening

pub(crate) fn replay_session_key(session_id: &str, model_group: &str) -> Option<String> {
    let session_id = session_id.trim();
    (!session_id.is_empty()).then(|| format!("{session_id}|{}", model_group.trim()))
}

pub(crate) fn replay_shortening_ladder(base_keep: usize) -> [(usize, Option<usize>); 4] {
    [
        (base_keep, None),
        (0, Some(2000)),
        (0, Some(1200)),
        (0, Some(700)),
    ]
}

fn clean_replay_shortening_entry(value: &Value, now: f64) -> Option<(f64, usize)> {
    let entry = value.as_object()?;
    if entry.get("version").and_then(Value::as_i64) != Some(REPLAY_SHORTENING_VERSION) {
        return None;
    }
    let marked_at = finite_number(entry.get("marked_at")?)?;
    let stage = entry.get("stage")?.as_i64()?;
    if marked_at <= 0.0 || now - marked_at > REPLAY_SHORTENING_TTL_SECONDS {
        return None;
    }
    Some((marked_at, stage.clamp(0, 3) as usize))
}

pub(crate) fn remember_replay_too_large(
    path: &Path,
    key: &str,
    now: f64,
    base_keep: usize,
) -> StoreResult<usize> {
    update_document(path, |payload| {
        let entries = payload.entry("sessions").or_insert_with(|| json!({}));
        if !entries.is_object() {
            *entries = json!({});
        }
        let entries = entries.as_object_mut().unwrap();
        entries.retain(|_, value| clean_replay_shortening_entry(value, now).is_some());
        let previous = entries
            .get(key)
            .and_then(|value| clean_replay_shortening_entry(value, now))
            .map_or(-1_i64, |(_, stage)| stage as i64);
        let stage = (previous + 1).clamp(0, 3) as usize;
        entries.insert(
            key.to_owned(),
            json!({"marked_at": now, "stage": stage, "version": REPLAY_SHORTENING_VERSION}),
        );
        if entries.len() > REPLAY_SHORTENING_LIMIT {
            let mut ages: Vec<_> = entries
                .iter()
                .filter_map(|(name, value)| {
                    Some((name.clone(), clean_replay_shortening_entry(value, now)?.0))
                })
                .collect();
            ages.sort_by(|left, right| left.1.total_cmp(&right.1));
            for (name, _) in ages
                .into_iter()
                .take(entries.len() - REPLAY_SHORTENING_LIMIT)
            {
                entries.remove(&name);
            }
        }
        let _ = replay_shortening_ladder(base_keep);
        stage
    })
}

pub(crate) fn session_replay_shortening(
    path: &Path,
    key: &str,
    now: f64,
    base_keep: usize,
) -> StoreResult<Option<(usize, Option<usize>)>> {
    let entry = update_document_read_only(path, |payload| {
        payload
            .get("sessions")
            .and_then(|entries| entries.get(key))
            .and_then(|value| clean_replay_shortening_entry(value, now))
    })?;
    Ok(entry.map(|(_, stage)| replay_shortening_ladder(base_keep)[stage]))
}

pub(crate) fn forget_replay_too_large(path: &Path, key: &str) -> StoreResult<()> {
    update_document(path, |payload| {
        if let Some(entries) = payload.get_mut("sessions").and_then(Value::as_object_mut) {
            entries.remove(key);
        }
    })
}

// ---------------------------------------------------------------------------
// Chat tool-loop recovery

pub(crate) fn canonical_json(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            Value::Object(fields) => {
                let ordered: BTreeMap<_, _> = fields
                    .iter()
                    .map(|(key, value)| (key.clone(), sorted(value)))
                    .collect();
                Value::Object(ordered.into_iter().collect())
            }
            _ => value.clone(),
        }
    }
    serde_json::to_string(&sorted(value)).unwrap_or_default()
}

pub(crate) fn chat_loop_transcript_key(messages: &Value, session_id: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(canonical_json(messages).as_bytes());
    let digest = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    match session_id.filter(|value| !value.trim().is_empty()) {
        Some(session_id) => format!("session:{session_id}:{digest}"),
        None => format!("messages:{digest}"),
    }
}

pub(crate) fn chat_loop_recovery_keys(keys: &[Option<&str>]) -> Vec<String> {
    let mut result = Vec::new();
    for key in keys.into_iter().flatten() {
        let key = key.trim();
        if !key.is_empty() && !result.iter().any(|existing| existing == key) {
            result.push(key.to_owned());
        }
    }
    result
}

fn prune_chat_loop_requests(entries: &mut Map<String, Value>, now: f64) {
    entries.retain(|_, value| {
        finite_number(value).is_some_and(|marked_at| now - marked_at < CHAT_TOOL_LOOP_TTL_SECONDS)
    });
}

pub(crate) fn claim_chat_loop_recovery(
    path: &Path,
    request_ids: &[String],
    now: f64,
) -> StoreResult<bool> {
    if request_ids.is_empty() {
        return Ok(true);
    }
    update_document(path, |payload| {
        let requests = payload.entry("requests").or_insert_with(|| json!({}));
        if !requests.is_object() {
            *requests = json!({});
        }
        let requests = requests.as_object_mut().unwrap();
        prune_chat_loop_requests(requests, now);
        let already = request_ids.iter().any(|key| requests.contains_key(key));
        if !already {
            for key in request_ids {
                requests.insert(key.clone(), now.into());
            }
        }
        !already
    })
}

pub(crate) fn chat_loop_recovery_marked(
    path: &Path,
    request_ids: &[String],
    now: f64,
) -> StoreResult<bool> {
    update_document_read_only(path, |payload| {
        payload
            .get("requests")
            .and_then(Value::as_object)
            .is_some_and(|requests| {
                request_ids.iter().any(|key| {
                    requests
                        .get(key)
                        .and_then(finite_number)
                        .is_some_and(|marked_at| now - marked_at < CHAT_TOOL_LOOP_TTL_SECONDS)
                })
            })
    })
}

pub(crate) fn mark_chat_loop_recovery(
    path: &Path,
    request_ids: &[String],
    now: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        let requests = payload.entry("requests").or_insert_with(|| json!({}));
        if !requests.is_object() {
            *requests = json!({});
        }
        let requests = requests.as_object_mut().unwrap();
        prune_chat_loop_requests(requests, now);
        for key in request_ids {
            requests.insert(key.clone(), now.into());
        }
        while requests.len() > 1024 {
            let oldest = requests
                .iter()
                .min_by(|left, right| {
                    number_or_zero(Some(left.1)).total_cmp(&number_or_zero(Some(right.1)))
                })
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                requests.remove(&oldest);
            } else {
                break;
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Deployment cooldown and capability state

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(values)) => !values.is_empty(),
        Some(Value::Object(values)) => !values.is_empty(),
    }
}

pub(crate) fn recent_transport_cut_strikes(state: &Value, now: f64) -> Vec<f64> {
    state
        .get("stream_cut_strikes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(finite_number)
        .filter(|stamp| now - *stamp <= TRANSPORT_CUT_CORRELATION_WINDOW_SECONDS)
        .collect()
}

pub(crate) fn clean_cooldown_state(value: &Value, now: Option<f64>) -> Option<Value> {
    let state = value.as_object()?;
    let mut cleaned = state.clone();
    let reference = now.unwrap_or_else(epoch);
    let cooldown_until = number_or_zero(cleaned.get("cooldown_until"));
    if cooldown_until > 0.0 && now.is_some_and(|now| cooldown_until <= now) {
        return None;
    }
    let strikes = recent_transport_cut_strikes(value, reference);
    if strikes.is_empty() {
        cleaned.remove("stream_cut_strikes");
    } else {
        cleaned.insert(
            "stream_cut_strikes".into(),
            Value::Array(strikes.iter().copied().map(Value::from).collect()),
        );
    }
    if truthy(cleaned.get("correlated_transport_cut"))
        && cooldown_until <= reference
        && strikes.is_empty()
        && !truthy(cleaned.get("item_cap_cut"))
        && !truthy(cleaned.get("hedge_loss"))
    {
        return None;
    }
    let failures = int_or_zero(cleaned.get("failures")).max(0);
    cleaned.insert("failures".into(), failures.into());
    cleaned.insert("cooldown_until".into(), cooldown_until.into());
    Some(Value::Object(cleaned))
}

pub(crate) fn prune_cooldowns(payload: &mut Map<String, Value>, now: f64) {
    payload.insert("schema_version".into(), 1.into());
    let cooldowns = payload.entry("cooldowns").or_insert_with(|| json!({}));
    if !cooldowns.is_object() {
        *cooldowns = json!({});
    }
    let cooldowns = cooldowns.as_object_mut().unwrap();
    cooldowns.retain(|_, state| {
        let cleaned = clean_cooldown_state(state, Some(now));
        if let Some(cleaned) = cleaned {
            *state = cleaned;
            true
        } else {
            false
        }
    });
}

pub(crate) fn active_cooldown_for_key(
    payload: &Map<String, Value>,
    key: &str,
    now: f64,
) -> Option<Value> {
    let state = payload.get("cooldowns")?.get(key)?;
    let cooldown_until = number_or_zero(state.get("cooldown_until"));
    (cooldown_until > now)
        .then(|| clean_cooldown_state(state, Some(now)))
        .flatten()
}

pub(crate) struct TransportCutOutcome {
    pub cleared: Vec<(String, Value)>,
    pub correlated_with: Option<String>,
}

/// The transport-cut branch of the original `_record_deployment_failure_for_cooldown`.
///
/// A body cut by the transport is evidence about the path between this machine
/// and the provider, not always about the route.  The first host to report a
/// cut is parked under the ordinary one-strike rule.  When another host reports
/// the same shape inside the correlation window, it withdraws that cooldown and
/// every later cut in the window is recorded without a failure count.
pub(crate) fn apply_transport_cut_strike(
    payload: &mut Map<String, Value>,
    key: &str,
    deployment_id: Option<&str>,
    route_key: Option<&str>,
    metadata: &Map<String, Value>,
    threshold: u32,
    seconds: f64,
    now: f64,
    failure_reason: &str,
) -> (bool, i64, f64, TransportCutOutcome) {
    prune_cooldowns(payload, now);
    let cooldowns = payload
        .get_mut("cooldowns")
        .and_then(Value::as_object_mut)
        .unwrap();
    let request_host = metadata
        .get("api_base_host")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let mut correlated_with: Option<String> = None;
    if !request_host.is_empty() {
        for (other_key, other) in cooldowns.iter_mut() {
            if other_key == key || !other.is_object() {
                continue;
            }
            let strikes = recent_transport_cut_strikes(other, now);
            let Some(object) = other.as_object_mut() else {
                continue;
            };
            if strikes.is_empty() {
                object.remove("stream_cut_strikes");
                continue;
            }
            object.insert(
                "stream_cut_strikes".into(),
                Value::Array(strikes.iter().copied().map(Value::from).collect()),
            );
            let other_host = object
                .get("api_base_host")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !other_host.is_empty() && other_host != request_host && correlated_with.is_none() {
                correlated_with = Some(other_host.to_owned());
            }
        }
    }

    let mut cleared = Vec::new();
    if correlated_with.is_some() {
        for (other_key, other) in cooldowns.iter_mut() {
            let recent_cut = !recent_transport_cut_strikes(other, now).is_empty();
            let Some(object) = other.as_object_mut() else {
                continue;
            };
            if object.get("last_failure_reason").and_then(Value::as_str)
                != Some("upstream-truncated-stream")
            {
                continue;
            }
            if number_or_zero(object.get("cooldown_until")) <= now {
                continue;
            }
            if !recent_cut {
                continue;
            }
            let mut snapshot = object.clone();
            snapshot.insert("cooldown_key".into(), other_key.clone().into());
            cleared.push((other_key.clone(), Value::Object(snapshot)));
            object.insert("failures".into(), 0.into());
            object.insert("cooldown_until".into(), 0.0.into());
            object.insert("correlated_transport_cut".into(), true.into());
            object.insert("correlated_with".into(), request_host.clone().into());
        }
    }

    let mut state = cooldowns
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let as_value = Value::Object(state.clone());
    let mut strikes = recent_transport_cut_strikes(&as_value, now);
    strikes.push(now);
    if strikes.len() > TRANSPORT_CUT_STRIKES_MAX {
        let excess = strikes.len() - TRANSPORT_CUT_STRIKES_MAX;
        strikes.drain(..excess);
    }
    state.insert(
        "stream_cut_strikes".into(),
        Value::Array(strikes.into_iter().map(Value::from).collect()),
    );

    if let Some(correlated) = correlated_with.as_ref() {
        if number_or_zero(state.get("cooldown_until")) <= now {
            let previous_reason = state
                .get("last_failure_reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if previous_reason.is_empty() || previous_reason == "upstream-truncated-stream" {
                state.insert("failures".into(), 0.into());
                state.insert("last_failure_at".into(), now.into());
                state.insert(
                    "last_failure_reason".into(),
                    failure_reason.to_owned().into(),
                );
                state.insert("correlated_transport_cut".into(), true.into());
                state.insert("correlated_with".into(), correlated.clone().into());
            }
        }
        state.insert("network_failure".into(), false.into());
        if let Some(deployment_id) = deployment_id {
            state.insert("deployment_id".into(), deployment_id.to_owned().into());
        }
        if let Some(route_key) = route_key {
            state.insert("route_key".into(), route_key.to_owned().into());
        }
        for (name, value) in metadata {
            if non_empty(value) {
                state.insert(name.clone(), value.clone());
            }
        }
        let failures = int_or_zero(state.get("failures")).max(0);
        let cooldown_until = number_or_zero(state.get("cooldown_until"));
        cooldowns.insert(key.to_owned(), Value::Object(state));
        return (
            false,
            failures,
            cooldown_until,
            TransportCutOutcome {
                cleared,
                correlated_with,
            },
        );
    }

    let failures = int_or_zero(state.get("failures")).max(0) + 1;
    state.insert("failures".into(), failures.into());
    state.insert("last_failure_at".into(), now.into());
    state.insert(
        "last_failure_reason".into(),
        failure_reason.to_owned().into(),
    );
    state.insert("network_failure".into(), false.into());
    if let Some(deployment_id) = deployment_id {
        state.insert("deployment_id".into(), deployment_id.to_owned().into());
    }
    if let Some(route_key) = route_key {
        state.insert("route_key".into(), route_key.to_owned().into());
    }
    for (name, value) in metadata {
        if non_empty(value) {
            state.insert(name.clone(), value.clone());
        }
    }
    let previous_until = number_or_zero(state.get("cooldown_until"));
    let mut started = false;
    let mut cooldown_until = previous_until;
    if threshold > 0 && failures >= threshold as i64 && seconds > 0.0 {
        let until = now + seconds;
        state.insert("cooldown_until".into(), until.into());
        started = until > previous_until;
        cooldown_until = until;
    }
    cooldowns.insert(key.to_owned(), Value::Object(state));
    prune_cooldowns(payload, now);
    (
        started,
        failures,
        cooldown_until,
        TransportCutOutcome {
            cleared,
            correlated_with,
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CooldownStrike {
    Ordinary,
    ItemCap,
    HedgeLoss,
}

pub(crate) fn apply_cooldown_strike(
    payload: &mut Map<String, Value>,
    key: &str,
    deployment_id: Option<&str>,
    route_key: Option<&str>,
    metadata: &Map<String, Value>,
    strike: CooldownStrike,
    threshold: u32,
    seconds: f64,
    now: f64,
    network_failure: bool,
    failure_reason: &str,
) -> (bool, i64, f64) {
    prune_cooldowns(payload, now);
    let cooldowns = payload
        .get_mut("cooldowns")
        .and_then(Value::as_object_mut)
        .unwrap();
    let mut state = cooldowns
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let failures = match strike {
        CooldownStrike::Ordinary => int_or_zero(state.get("failures")).max(0) + 1,
        CooldownStrike::ItemCap => {
            let mut strikes = recent_strikes(
                &state,
                "item_cap_strikes",
                now,
                ITEM_CAP_COOLDOWN_WINDOW_SECONDS,
            );
            strikes.push(now);
            let failures = strikes.len() as i64;
            state.insert(
                "item_cap_strikes".into(),
                Value::Array(strikes.into_iter().map(Value::from).collect()),
            );
            state.insert("item_cap_cut".into(), true.into());
            failures
        }
        CooldownStrike::HedgeLoss => {
            let mut strikes = recent_strikes(
                &state,
                "hedge_loss_strikes",
                now,
                HEDGE_LOSS_COOLDOWN_WINDOW_SECONDS,
            );
            strikes.push(now);
            let failures = strikes.len() as i64;
            state.insert(
                "hedge_loss_strikes".into(),
                Value::Array(strikes.into_iter().map(Value::from).collect()),
            );
            state.insert("hedge_loss".into(), true.into());
            failures
        }
    };
    state.insert("failures".into(), failures.into());
    state.insert("last_failure_at".into(), now.into());
    state.insert("last_failure_reason".into(), failure_reason.into());
    state.insert("network_failure".into(), network_failure.into());
    if let Some(deployment_id) = deployment_id {
        state.insert("deployment_id".into(), deployment_id.into());
    }
    if let Some(route_key) = route_key {
        state.insert("route_key".into(), route_key.into());
    }
    for (name, value) in metadata {
        if !non_empty(value) {
            continue;
        }
        state.insert(name.clone(), value.clone());
    }
    let previous_until = number_or_zero(state.get("cooldown_until"));
    let mut started = false;
    let mut cooldown_until = previous_until;
    if threshold > 0 && failures >= threshold as i64 && seconds > 0.0 {
        let until = now + seconds;
        state.insert("cooldown_until".into(), until.into());
        started = until > previous_until;
        cooldown_until = until;
    }
    cooldowns.insert(key.to_owned(), Value::Object(state));
    prune_cooldowns(payload, now);
    (started, failures, cooldown_until)
}

fn recent_strikes(state: &Map<String, Value>, key: &str, now: f64, window: f64) -> Vec<f64> {
    state
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(finite_number)
        .filter(|stamp| now - *stamp <= window)
        .collect()
}

pub(crate) fn clear_cooldowns_after_success(
    payload: &mut Map<String, Value>,
    keys: &[String],
    now: f64,
) -> (bool, i64) {
    prune_cooldowns(payload, now);
    let had_active = keys
        .iter()
        .any(|key| active_cooldown_for_key(payload, key, now).is_some());
    let cooldowns = payload
        .get_mut("cooldowns")
        .and_then(Value::as_object_mut)
        .unwrap();
    for key in keys {
        let Some(existing) = cooldowns.get(key).and_then(Value::as_object).cloned() else {
            cooldowns.remove(key);
            continue;
        };
        if truthy(existing.get("item_cap_cut")) || truthy(existing.get("hedge_loss")) {
            let mut state = existing;
            let mut in_window = 0usize;
            for (name, window) in [
                ("item_cap_strikes", ITEM_CAP_COOLDOWN_WINDOW_SECONDS),
                ("hedge_loss_strikes", HEDGE_LOSS_COOLDOWN_WINDOW_SECONDS),
            ] {
                let strikes = recent_strikes(&state, name, now, window);
                if strikes.is_empty() {
                    state.remove(name);
                } else {
                    in_window = in_window.max(strikes.len());
                    state.insert(
                        name.into(),
                        Value::Array(strikes.into_iter().map(Value::from).collect()),
                    );
                }
            }
            if in_window > 0 || number_or_zero(state.get("cooldown_until")) > now {
                let failures = int_or_zero(state.get("failures")).max(in_window as i64);
                state.insert("failures".into(), failures.into());
                cooldowns.insert(key.clone(), Value::Object(state));
                continue;
            }
            cooldowns.remove(key);
            continue;
        }
        if truthy(existing.get("correlated_transport_cut"))
            && number_or_zero(existing.get("cooldown_until")) <= now
        {
            cooldowns.remove(key);
            continue;
        }
        cooldowns.remove(key);
    }
    let remaining = keys
        .iter()
        .filter_map(|key| cooldowns.get(key))
        .map(|state| int_or_zero(state.get("failures")).max(0))
        .max()
        .unwrap_or_default();
    (had_active, remaining)
}

fn prune_expiring_map<'a>(
    payload: &'a mut Map<String, Value>,
    name: &str,
    now: f64,
    clean: impl Fn(&Value, f64) -> Option<Value>,
) -> &'a mut Map<String, Value> {
    let states = payload.entry(name.to_owned()).or_insert_with(|| json!({}));
    if !states.is_object() {
        *states = json!({});
    }
    let states = states.as_object_mut().unwrap();
    states.retain(|_, value| {
        let cleaned = clean(value, now);
        if let Some(cleaned) = cleaned {
            *value = cleaned;
            true
        } else {
            false
        }
    });
    states
}

// ---------------------------------------------------------------------------
// Protocol fallback memory

pub(crate) fn protocol_fallback_key(deployment_id: &str, client_surface: &str) -> Option<String> {
    let deployment_id = deployment_id.trim();
    let client_surface = normalize_surface(&Value::String(client_surface.to_owned()))?;
    (!deployment_id.is_empty()).then(|| format!("{deployment_id}|{client_surface}"))
}

fn clean_protocol_fallback(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    let fallback = normalize_surface(state.get("fallback_surface")?)?;
    let client = normalize_surface(state.get("client_surface")?)?;
    let from = normalize_surface(state.get("from_surface")?)?;
    let expires_at = number_or_zero(state.get("expires_at"));
    if expires_at <= 0.0 || expires_at <= now {
        return None;
    }
    let mut cleaned = state.clone();
    cleaned.insert("fallback_surface".into(), fallback.into());
    cleaned.insert("client_surface".into(), client.into());
    cleaned.insert("from_surface".into(), from.into());
    cleaned.insert("expires_at".into(), expires_at.into());
    Some(Value::Object(cleaned))
}

pub(crate) fn protocol_fallback_state(
    path: &Path,
    key: &str,
    configured_surface: &str,
    now: f64,
) -> StoreResult<Option<Value>> {
    update_document_read_only(path, |payload| {
        let state = payload.get(PROTOCOL_FALLBACKS)?.get(key)?;
        let cleaned = clean_protocol_fallback(state, now)?;
        (cleaned["fallback_surface"].as_str() == Some(configured_surface)).then_some(cleaned)
    })
}

pub(crate) fn record_protocol_fallback(
    path: &Path,
    key: &str,
    state: Value,
    now: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        payload.insert("schema_version".into(), 1.into());
        let states = prune_expiring_map(payload, PROTOCOL_FALLBACKS, now, clean_protocol_fallback);
        states.insert(key.to_owned(), state);
    })
}

pub(crate) fn clear_protocol_fallback(path: &Path, key: &str) -> StoreResult<Option<Value>> {
    update_document(path, |payload| {
        payload
            .get_mut(PROTOCOL_FALLBACKS)
            .and_then(Value::as_object_mut)
            .and_then(|states| states.remove(key))
    })
}

// ---------------------------------------------------------------------------
// Client fingerprint memory

fn clean_client_fingerprint(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    let expires_at = number_or_zero(state.get("expires_at"));
    if expires_at <= 0.0 || expires_at <= now {
        return None;
    }
    let mut cleaned = state.clone();
    cleaned.insert("expires_at".into(), expires_at.into());
    let detected_at = number_or_zero(state.get("detected_at"));
    cleaned.insert("detected_at".into(), detected_at.into());
    if cleaned.get("profile").and_then(Value::as_str) != Some("claude-code") {
        cleaned.insert("profile".into(), "claude-code".into());
    }
    Some(Value::Object(cleaned))
}

pub(crate) fn record_client_fingerprint(
    path: &Path,
    key: &str,
    state: Value,
    now: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        payload.insert("schema_version".into(), 1.into());
        let states = prune_expiring_map(payload, CLIENT_FINGERPRINT, now, clean_client_fingerprint);
        states.insert(key.to_owned(), state);
    })
}

pub(crate) fn active_client_fingerprint(
    path: &Path,
    keys: &[String],
    now: f64,
) -> StoreResult<Option<Value>> {
    update_document_read_only(path, |payload| {
        let marks = payload.get(CLIENT_FINGERPRINT)?.as_object()?;
        keys.iter().find_map(|key| {
            marks
                .get(key)
                .and_then(|value| clean_client_fingerprint(value, now))
        })
    })
}

// ---------------------------------------------------------------------------
// Codex compaction, image-tool and web-search capability memories

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CompactionProbe {
    Cached(String),
    Waiting,
    Probe(String),
}

fn clean_compaction_capability(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    let status = state.get("status")?.as_str()?;
    if !matches!(status, "supported" | "unsupported" | "probing") {
        return None;
    }
    let expires_at = finite_number(state.get("expires_at")?)?;
    if expires_at <= 0.0 || expires_at <= now {
        return None;
    }
    let mut cleaned = state.clone();
    cleaned.insert("status".into(), status.into());
    cleaned.insert("expires_at".into(), expires_at.into());
    let detected_at = number_or_zero(state.get("detected_at"));
    cleaned.insert("detected_at".into(), detected_at.into());
    Some(Value::Object(cleaned))
}

pub(crate) fn compaction_capability_status(
    path: &Path,
    key: &str,
    now: f64,
) -> StoreResult<Option<String>> {
    update_document_read_only(path, |payload| {
        let state = payload
            .get(CODEX_COMPACTION_CAPABILITIES)?
            .get(key)
            .and_then(|value| clean_compaction_capability(value, now))?;
        state["status"].as_str().map(str::to_owned)
    })
}

pub(crate) fn claim_compaction_probe(
    path: &Path,
    key: &str,
    deployment_id: Option<&str>,
    route_key: Option<&str>,
    lease_id: &str,
    now: f64,
) -> StoreResult<CompactionProbe> {
    update_document(path, |payload| {
        payload.insert("schema_version".into(), 1.into());
        let states = prune_expiring_map(
            payload,
            CODEX_COMPACTION_CAPABILITIES,
            now,
            clean_compaction_capability,
        );
        if let Some(state) = states
            .get(key)
            .and_then(|value| clean_compaction_capability(value, now))
        {
            match state["status"].as_str().unwrap_or_default() {
                "supported" | "unsupported" => {
                    return CompactionProbe::Cached(state["status"].as_str().unwrap().to_owned());
                }
                "probing" => return CompactionProbe::Waiting,
                _ => {}
            }
        }
        states.insert(
            key.to_owned(),
            json!({
                "status": "probing",
                "lease_id": lease_id,
                "deployment_id": deployment_id,
                "route_key": route_key,
                "detected_at": now,
                "expires_at": now + COMPACTION_PROBE_LEASE_SECONDS,
            }),
        );
        CompactionProbe::Probe(lease_id.to_owned())
    })
}

pub(crate) fn record_compaction_capability(
    path: &Path,
    key: &str,
    deployment_id: Option<&str>,
    route_key: Option<&str>,
    status: &str,
    lease_id: Option<&str>,
    now: f64,
    ttl: f64,
) -> StoreResult<bool> {
    if !matches!(status, "supported" | "unsupported") || !ttl.is_finite() || ttl <= 0.0 {
        return Ok(false);
    }
    update_document(path, |payload| {
        payload.insert("schema_version".into(), 1.into());
        let states = prune_expiring_map(
            payload,
            CODEX_COMPACTION_CAPABILITIES,
            now,
            clean_compaction_capability,
        );
        if let Some(lease_id) = lease_id {
            let active = states
                .get(key)
                .and_then(|value| clean_compaction_capability(value, now));
            if active.as_ref().is_none_or(|active| {
                active["status"].as_str() != Some("probing")
                    || active["lease_id"].as_str() != Some(lease_id)
            }) {
                return false;
            }
        }
        states.insert(
            key.to_owned(),
            json!({
                "status": status,
                "deployment_id": deployment_id,
                "route_key": route_key,
                "detected_at": now,
                "expires_at": now + ttl,
            }),
        );
        true
    })
}

pub(crate) fn release_compaction_probe(
    path: &Path,
    key: &str,
    lease_id: &str,
    now: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        let Some(states) = payload
            .get_mut(CODEX_COMPACTION_CAPABILITIES)
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let matches = states.get(key).is_some_and(|value| {
            clean_compaction_capability(value, now).is_some_and(|state| {
                state["status"].as_str() == Some("probing")
                    && state["lease_id"].as_str() == Some(lease_id)
            })
        });
        if matches {
            states.remove(key);
        }
    })
}

fn clean_expiring_unsupported(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    let expires_at = number_or_zero(state.get("expires_at"));
    if expires_at <= 0.0 || expires_at <= now {
        return None;
    }
    let mut cleaned = state.clone();
    cleaned.insert("expires_at".into(), expires_at.into());
    cleaned.insert(
        "detected_at".into(),
        number_or_zero(state.get("detected_at")).into(),
    );
    Some(Value::Object(cleaned))
}

fn clean_web_search_unsupported(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    if state
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status != "unsupported")
    {
        return None;
    }
    let mut cleaned = clean_expiring_unsupported(value, now)?;
    cleaned["status"] = "unsupported".into();
    Some(cleaned)
}

pub(crate) fn record_image_tool_unsupported(
    path: &Path,
    key: &str,
    state: Value,
    now: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        payload.insert("schema_version".into(), 1.into());
        let states = prune_expiring_map(
            payload,
            IMAGE_TOOL_UNSUPPORTED,
            now,
            clean_expiring_unsupported,
        );
        states.insert(key.to_owned(), state);
    })
}

pub(crate) fn image_tool_unsupported_state(
    path: &Path,
    key: &str,
    now: f64,
) -> StoreResult<Option<Value>> {
    update_document_read_only(path, |payload| {
        payload
            .get(IMAGE_TOOL_UNSUPPORTED)?
            .get(key)
            .and_then(|value| clean_expiring_unsupported(value, now))
    })
}

pub(crate) fn active_image_tool_unsupported_keys(
    path: &Path,
    now: f64,
) -> StoreResult<Vec<String>> {
    update_document_read_only(path, |payload| {
        payload
            .get(IMAGE_TOOL_UNSUPPORTED)
            .and_then(Value::as_object)
            .map(|states| {
                states
                    .iter()
                    .filter_map(|(key, state)| {
                        clean_expiring_unsupported(state, now).map(|_| key.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}

pub(crate) fn record_web_search_tool_unsupported(
    path: &Path,
    key: &str,
    state: Value,
    now: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        payload.insert("schema_version".into(), 1.into());
        let states = prune_expiring_map(
            payload,
            WEB_SEARCH_TOOL_UNSUPPORTED,
            now,
            clean_web_search_unsupported,
        );
        states.insert(key.to_owned(), state);
    })
}

pub(crate) fn web_search_tool_unsupported_state(
    path: &Path,
    key: &str,
    now: f64,
) -> StoreResult<Option<Value>> {
    update_document_read_only(path, |payload| {
        payload
            .get(WEB_SEARCH_TOOL_UNSUPPORTED)?
            .get(key)
            .and_then(|value| clean_web_search_unsupported(value, now))
    })
}

// ---------------------------------------------------------------------------
// Replay requirements and output-token caps

pub(crate) fn reasoning_replay_cache_key(deployment_id: &str, wire: &str) -> Option<String> {
    let deployment_id = deployment_id.trim();
    let wire = match wire.trim() {
        "responses" => "responses",
        "chat" => "chat",
        _ => return None,
    };
    (!deployment_id.is_empty()).then(|| format!("id:{deployment_id}:{wire}"))
}

pub(crate) fn reasoning_replay_wire(body: &Value) -> Option<&'static str> {
    if body.get("input").is_some_and(Value::is_array) {
        Some("responses")
    } else if body.get("messages").is_some_and(Value::is_array) {
        Some("chat")
    } else {
        None
    }
}

fn clean_reasoning_replay(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    if state.get("status").and_then(Value::as_str) != Some("required") {
        return None;
    }
    let expires_at = finite_number(state.get("expires_at")?)?;
    (expires_at > now).then(|| Value::Object(state.clone()))
}

pub(crate) fn record_reasoning_replay_requirement(
    path: &Path,
    key: &str,
    now: f64,
    ttl: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        let entries =
            prune_expiring_map(payload, REASONING_TEXT_REPLAY, now, clean_reasoning_replay);
        entries.insert(
            key.to_owned(),
            json!({
                "status": "required",
                "cache_key": key,
                "detected_at": now,
                "expires_at": now + ttl,
            }),
        );
    })
}

pub(crate) fn reasoning_replay_required(path: &Path, key: &str, now: f64) -> StoreResult<bool> {
    update_document_read_only(path, |payload| {
        payload
            .get(REASONING_TEXT_REPLAY)
            .and_then(|entries| entries.get(key))
            .and_then(|value| clean_reasoning_replay(value, now))
            .is_some()
    })
}

pub(crate) fn thinking_signature_cache_key(
    session_id: Option<&str>,
    deployment: &str,
) -> Option<String> {
    let deployment = deployment.trim();
    if deployment.is_empty() {
        return None;
    }
    let session = session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("-");
    Some(format!("session:{session}:route:{deployment}"))
}

fn clean_thinking_signature(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    if !matches!(
        state.get("status").and_then(Value::as_str),
        Some("unsigned" | "declined")
    ) {
        return None;
    }
    let expires_at = finite_number(state.get("expires_at")?)?;
    if expires_at <= now {
        return None;
    }
    let mut cleaned = state.clone();
    cleaned.insert("expires_at".into(), expires_at.into());
    Some(Value::Object(cleaned))
}

pub(crate) fn record_thinking_signature_requirement(
    path: &Path,
    key: &str,
    status: &str,
    now: f64,
    ttl: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        let entries = prune_expiring_map(
            payload,
            THINKING_SIGNATURE_REPLAY,
            now,
            clean_thinking_signature,
        );
        entries.insert(
            key.to_owned(),
            json!({
                "status": status,
                "cache_key": key,
                "detected_at": now,
                "expires_at": now + ttl,
            }),
        );
    })
}

pub(crate) fn thinking_signature_requirement(
    path: &Path,
    key: &str,
    now: f64,
) -> StoreResult<Option<Value>> {
    update_document_read_only(path, |payload| {
        payload
            .get(THINKING_SIGNATURE_REPLAY)
            .and_then(|entries| entries.get(key))
            .and_then(|value| clean_thinking_signature(value, now))
    })
}

fn clean_reasoning_parameters_compat(value: &Value, now: f64) -> Option<Value> {
    let state = value.as_object()?;
    match state.get("status") {
        None | Some(Value::Null) => {}
        Some(Value::String(status)) if status == "compat" => {}
        Some(_) => return None,
    }
    let mode = state.get("mode")?.as_str()?;
    if !matches!(mode, "strip" | "google_thinking_level") {
        return None;
    }
    let expires_at = finite_number(state.get("expires_at")?)?;
    if expires_at <= 0.0 || expires_at <= now {
        return None;
    }
    let mut cleaned = state.clone();
    cleaned.insert("status".into(), "compat".into());
    cleaned.insert("expires_at".into(), expires_at.into());
    cleaned.insert(
        "detected_at".into(),
        state
            .get("detected_at")
            .and_then(finite_number)
            .unwrap_or(0.0)
            .into(),
    );
    Some(Value::Object(cleaned))
}

pub(crate) fn reasoning_parameters_compat(
    path: &Path,
    key: &str,
    now: f64,
) -> StoreResult<Option<Value>> {
    update_document_read_only(path, |payload| {
        payload
            .get(REASONING_PARAMETERS_COMPAT)
            .and_then(|entries| entries.get(key))
            .and_then(|value| clean_reasoning_parameters_compat(value, now))
    })
}

pub(crate) fn record_reasoning_parameters_compat(
    path: &Path,
    key: &str,
    state: &Value,
    now: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        let entries = prune_expiring_map(
            payload,
            REASONING_PARAMETERS_COMPAT,
            now,
            clean_reasoning_parameters_compat,
        );
        match clean_reasoning_parameters_compat(state, now) {
            Some(cleaned) => {
                entries.insert(key.to_owned(), cleaned);
            }
            None => {
                entries.remove(key);
            }
        }
    })
}

fn clean_output_token_cap(value: &Value, now: f64) -> Option<i64> {
    let state = value.as_object()?;
    let cap = int_or_zero(state.get("cap"));
    if cap <= 0 {
        return None;
    }
    let expires_at = finite_number(state.get("expires_at")?)?;
    (expires_at > now).then_some(cap)
}

pub(crate) fn output_token_cap(path: &Path, key: &str, now: f64) -> StoreResult<Option<i64>> {
    update_document_read_only(path, |payload| {
        payload
            .get(OUTPUT_TOKEN_CAPS)
            .and_then(|entries| entries.get(key))
            .and_then(|value| clean_output_token_cap(value, now))
    })
}

pub(crate) fn record_output_token_cap(
    path: &Path,
    key: &str,
    cap: i64,
    deployment_id: Option<&str>,
    route_key: Option<&str>,
    now: f64,
    ttl: f64,
) -> StoreResult<()> {
    update_document(path, |payload| {
        payload.entry("schema_version").or_insert(1.into());
        let entries = prune_expiring_map(payload, OUTPUT_TOKEN_CAPS, now, |value, now| {
            clean_output_token_cap(value, now).map(|_| value.clone())
        });
        entries.insert(
            key.to_owned(),
            json!({
                "cap": cap,
                "deployment_id": deployment_id,
                "route_key": route_key,
                "detected_at": now,
                "expires_at": if ttl > 0.0 { now + ttl } else { 0.0 },
            }),
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(name);
        (directory, path)
    }

    #[test]
    fn route_recovery_state_merges_touches_and_removes_like_the_original() {
        let (_directory, path) = temp_path("route-recovery-state.json");
        let key = upsert_route_recovery_state(
            &path,
            &Map::from_iter([
                ("key".into(), " request:abc  sk-12345678 ".into()),
                ("status".into(), "polling".into()),
                ("attempt".into(), 1.into()),
                ("empty".into(), "".into()),
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(key, "request:abc sk-***");
        let started = read_document(&path).unwrap()["recoveries"][&key]["started_at"]
            .as_str()
            .unwrap()
            .to_owned();
        upsert_route_recovery_state(
            &path,
            &Map::from_iter([
                ("key".into(), key.clone().into()),
                ("status".into(), "recovered".into()),
                ("attempt".into(), 2.into()),
            ]),
        )
        .unwrap();
        let document = read_document(&path).unwrap();
        let saved = &document["recoveries"][&key];
        assert_eq!(saved["started_at"], started);
        assert_eq!(saved["status"], "recovered");
        assert_eq!(saved["attempt"], 2);
        assert!(saved.get("empty").is_none());
        assert!(document["updated_at"].is_string());

        touch_route_recovery_state(&path, &key).unwrap();
        remove_route_recovery_state(&path, &key).unwrap();
        assert!(
            read_document(&path).unwrap()["recoveries"]
                .get(&key)
                .is_none()
        );
    }

    #[test]
    fn replay_shortening_walks_the_ladder_and_expires_old_marks() {
        let (_directory, path) = temp_path("replay-shortening.json");
        let now = 1_800_000_000.0;
        assert_eq!(
            remember_replay_too_large(&path, "thread|model", now, 8).unwrap(),
            0
        );
        assert_eq!(
            session_replay_shortening(&path, "thread|model", now + 1.0, 8)
                .unwrap()
                .unwrap(),
            (8, None)
        );
        assert_eq!(
            remember_replay_too_large(&path, "thread|model", now + 2.0, 8).unwrap(),
            1
        );
        assert_eq!(
            session_replay_shortening(&path, "thread|model", now + 3.0, 8)
                .unwrap()
                .unwrap(),
            (0, Some(2000))
        );
        assert!(
            session_replay_shortening(
                &path,
                "thread|model",
                now + REPLAY_SHORTENING_TTL_SECONDS + 10.0,
                8
            )
            .unwrap()
            .is_none()
        );
        remember_replay_too_large(&path, "thread|model", now + 4.0, 8).unwrap();
        forget_replay_too_large(&path, "thread|model").unwrap();
        assert!(
            read_document(&path).unwrap()["sessions"]
                .get("thread|model")
                .is_none()
        );
    }

    #[test]
    fn chat_tool_loop_claim_is_shared_once_and_expires() {
        let (_directory, path) = temp_path("chat-tool-loop-recovery.json");
        let now = 1_800_000_000.0;
        let keys = vec!["trace:1".to_owned(), "messages:abc".to_owned()];
        assert!(claim_chat_loop_recovery(&path, &keys, now).unwrap());
        assert!(!claim_chat_loop_recovery(&path, &["messages:abc".to_owned()], now + 1.0).unwrap());
        assert!(chat_loop_recovery_marked(&path, &keys, now + 2.0).unwrap());
        assert!(
            claim_chat_loop_recovery(&path, &keys, now + CHAT_TOOL_LOOP_TTL_SECONDS + 1.0).unwrap()
        );
    }

    #[test]
    fn hedge_and_item_cap_strikes_survive_success_and_drive_cooldowns() {
        let (_directory, path) = temp_path("deployment-cooldowns.json");
        let now = 1_800_000_000.0;
        let mut metadata = Map::new();
        metadata.insert("api_base_host".into(), "relay.test".into());
        update_document(&path, |document| {
            let (started, failures, until) = apply_cooldown_strike(
                document,
                "id:route-a",
                Some("route-a"),
                None,
                &metadata,
                CooldownStrike::HedgeLoss,
                2,
                300.0,
                now,
                false,
                "hedge_loss",
            );
            assert!(!started);
            assert_eq!(failures, 1);
            assert_eq!(until, 0.0);
            clear_cooldowns_after_success(document, &["id:route-a".into()], now + 1.0);
            assert_eq!(
                document["cooldowns"]["id:route-a"]["hedge_loss_strikes"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            let (started, failures, until) = apply_cooldown_strike(
                document,
                "id:route-a",
                Some("route-a"),
                None,
                &metadata,
                CooldownStrike::HedgeLoss,
                2,
                300.0,
                now + 2.0,
                false,
                "hedge_loss",
            );
            assert!(started);
            assert_eq!(failures, 2);
            assert_eq!(until, now + 302.0);
        })
        .unwrap();
        let document = read_document(&path).unwrap();
        assert_eq!(document["schema_version"], 1);
        assert_eq!(document["cooldowns"]["id:route-a"]["hedge_loss"], true);
        assert_eq!(
            document["cooldowns"]["id:route-a"]["api_base_host"],
            "relay.test"
        );
    }

    #[test]
    fn capability_and_replay_memories_share_the_cooldown_document() {
        let (_directory, path) = temp_path("deployment-cooldowns.json");
        let now = 1_800_000_000.0;

        let key = protocol_fallback_key("route-a", "openai/responses").unwrap();
        record_protocol_fallback(
            &path,
            &key,
            json!({
                "deployment_id": "route-a",
                "client_surface": "openai/responses",
                "from_surface": "openai/responses",
                "fallback_surface": "openai/chat",
                "expires_at": now + 60.0,
            }),
            now,
        )
        .unwrap();
        assert_eq!(
            protocol_fallback_state(&path, &key, "openai/chat", now + 1.0)
                .unwrap()
                .unwrap()["fallback_surface"],
            "openai/chat"
        );
        assert!(
            protocol_fallback_state(&path, &key, "openai/chat", now + 61.0)
                .unwrap()
                .is_none()
        );

        record_client_fingerprint(
            &path,
            "id:route-a",
            json!({"detected_at": now, "expires_at": now + 60.0, "profile": "other"}),
            now,
        )
        .unwrap();
        assert_eq!(
            active_client_fingerprint(&path, &["id:route-a".into()], now + 1.0)
                .unwrap()
                .unwrap()["profile"],
            "claude-code"
        );

        let cap_key = "id:route-a|surface:openai/responses";
        assert_eq!(
            claim_compaction_probe(&path, cap_key, Some("route-a"), None, "lease-1", now).unwrap(),
            CompactionProbe::Probe("lease-1".into())
        );
        assert_eq!(
            claim_compaction_probe(&path, cap_key, Some("route-a"), None, "lease-2", now + 1.0)
                .unwrap(),
            CompactionProbe::Waiting
        );
        assert!(
            record_compaction_capability(
                &path,
                cap_key,
                Some("route-a"),
                None,
                "supported",
                Some("lease-1"),
                now + 2.0,
                COMPACTION_CAPABILITY_TTL_SECONDS,
            )
            .unwrap()
        );
        assert_eq!(
            compaction_capability_status(&path, cap_key, now + 3.0)
                .unwrap()
                .unwrap(),
            "supported"
        );

        let expiring_key = "id:route-expired|surface:openai/responses";
        assert_eq!(
            claim_compaction_probe(
                &path,
                expiring_key,
                Some("route-expired"),
                None,
                "lease-old",
                now
            )
            .unwrap(),
            CompactionProbe::Probe("lease-old".into())
        );
        assert_eq!(
            claim_compaction_probe(
                &path,
                expiring_key,
                Some("route-expired"),
                None,
                "lease-wait",
                now + COMPACTION_PROBE_LEASE_SECONDS - 0.1,
            )
            .unwrap(),
            CompactionProbe::Waiting
        );
        assert_eq!(
            claim_compaction_probe(
                &path,
                expiring_key,
                Some("route-expired"),
                None,
                "lease-new",
                now + COMPACTION_PROBE_LEASE_SECONDS,
            )
            .unwrap(),
            CompactionProbe::Probe("lease-new".into())
        );
        assert!(
            !record_compaction_capability(
                &path,
                expiring_key,
                Some("route-expired"),
                None,
                "supported",
                Some("lease-old"),
                now + COMPACTION_PROBE_LEASE_SECONDS + 0.1,
                COMPACTION_CAPABILITY_TTL_SECONDS,
            )
            .unwrap()
        );
        assert!(
            record_compaction_capability(
                &path,
                expiring_key,
                Some("route-expired"),
                None,
                "supported",
                Some("lease-new"),
                now + COMPACTION_PROBE_LEASE_SECONDS + 0.1,
                COMPACTION_CAPABILITY_TTL_SECONDS,
            )
            .unwrap()
        );

        record_image_tool_unsupported(
            &path,
            "id:route-a",
            json!({"deployment_id": "route-a", "detected_at": now, "expires_at": now + 60.0}),
            now,
        )
        .unwrap();
        assert_eq!(
            active_image_tool_unsupported_keys(&path, now + 1.0).unwrap(),
            vec!["id:route-a"]
        );

        let reasoning_key = reasoning_replay_cache_key("route-a", "chat").unwrap();
        record_reasoning_replay_requirement(
            &path,
            &reasoning_key,
            now,
            REASONING_REPLAY_TTL_SECONDS,
        )
        .unwrap();
        assert!(reasoning_replay_required(&path, &reasoning_key, now + 1.0).unwrap());

        let signature_key = thinking_signature_cache_key(Some("thread"), "route-a").unwrap();
        record_thinking_signature_requirement(
            &path,
            &signature_key,
            "unsigned",
            now,
            THINKING_SIGNATURE_TTL_SECONDS,
        )
        .unwrap();
        assert_eq!(
            thinking_signature_requirement(&path, &signature_key, now + 1.0)
                .unwrap()
                .unwrap()["status"],
            "unsigned"
        );
    }

    #[test]
    fn reasoning_parameters_compat_state_round_trips_and_expires() {
        let (_directory, path) = temp_path("deployment-cooldowns.json");
        let now = 1_800_000_000.0;
        let state = json!({
            "status": "compat",
            "mode": "google_thinking_level",
            "deployment_id": "baa28073",
            "route_key": "model|upstream",
            "upstream_model": "[次]gemini-3.8-flash",
            "detected_at": now,
            "expires_at": now + 1800.0,
        });
        record_reasoning_parameters_compat(&path, "id:baa28073", &state, now).unwrap();
        let stored = reasoning_parameters_compat(&path, "id:baa28073", now + 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(stored["status"], "compat");
        assert_eq!(stored["mode"], "google_thinking_level");
        assert_eq!(stored["detected_at"], now);
        assert!(
            reasoning_parameters_compat(&path, "id:baa28073", now + 1800.0)
                .unwrap()
                .is_none()
        );

        record_reasoning_parameters_compat(
            &path,
            "id:invalid-mode",
            &json!({
                "status": "compat",
                "mode": "other",
                "detected_at": now,
                "expires_at": now + 60.0,
            }),
            now,
        )
        .unwrap();
        assert!(
            reasoning_parameters_compat(&path, "id:invalid-mode", now)
                .unwrap()
                .is_none()
        );
        record_reasoning_parameters_compat(
            &path,
            "id:expired",
            &json!({
                "status": "compat",
                "mode": "strip",
                "detected_at": now,
                "expires_at": 0.0,
            }),
            now,
        )
        .unwrap();
        assert!(
            reasoning_parameters_compat(&path, "id:expired", now)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn python_and_rust_share_the_same_document_and_record_tables() {
        let (directory, path) = temp_path("deployment-cooldowns.json");
        let now = 1_800_000_000.0;
        let key = protocol_fallback_key("route-a", "openai/responses").unwrap();
        record_protocol_fallback(
            &path,
            &key,
            json!({
                "deployment_id": "route-a",
                "client_surface": "openai/responses",
                "from_surface": "openai/responses",
                "fallback_surface": "openai/chat",
                "expires_at": now + 60.0,
            }),
            now,
        )
        .unwrap();
        let database = database_path(&path);
        assert_eq!(database.file_name().unwrap(), DATABASE_NAME);
        let connection = rusqlite::Connection::open(&database).unwrap();
        let body: String = connection
            .query_row(
                "SELECT body FROM documents WHERE name='deployment-cooldowns.json'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(body.ends_with('\n'));
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            parsed["protocol_fallbacks"][&key]["fallback_surface"],
            "openai/chat"
        );
        assert!(directory.path().join("runtime-state.db").is_file());
    }

    fn transport_metadata(host: &str) -> Map<String, Value> {
        let mut metadata = Map::new();
        metadata.insert("api_base_host".into(), host.into());
        metadata.insert("model_group".into(), "deepseek".into());
        metadata
    }

    #[test]
    fn transport_cut_correlates_across_hosts_and_clears_the_first_cooldown() {
        let mut payload = Map::new();
        let first = apply_transport_cut_strike(
            &mut payload,
            "id:a",
            Some("a"),
            None,
            &transport_metadata("host-a"),
            1,
            300.0,
            1000.0,
            "upstream-truncated-stream",
        );
        assert!(first.0);
        assert_eq!(first.1, 1);
        assert_eq!(first.2, 1300.0);

        let second = apply_transport_cut_strike(
            &mut payload,
            "id:b",
            Some("b"),
            None,
            &transport_metadata("host-b"),
            1,
            300.0,
            1001.0,
            "upstream-truncated-stream",
        );
        assert!(!second.0);
        assert_eq!(second.3.cleared.len(), 1);
        assert_eq!(second.3.cleared[0].0, "id:a");
        assert_eq!(second.3.correlated_with.as_deref(), Some("host-a"));
        assert_eq!(payload["cooldowns"]["id:a"]["cooldown_until"], 0.0);
        assert_eq!(payload["cooldowns"]["id:a"]["failures"], 0);
        assert_eq!(
            payload["cooldowns"]["id:a"]["correlated_transport_cut"],
            true
        );
        assert_eq!(payload["cooldowns"]["id:a"]["correlated_with"], "host-b");
        assert_eq!(payload["cooldowns"]["id:b"]["failures"], 0);
        assert_eq!(
            payload["cooldowns"]["id:b"]["correlated_transport_cut"],
            true
        );
        assert_eq!(payload["cooldowns"]["id:b"]["correlated_with"], "host-a");
        assert_eq!(
            payload["cooldowns"]["id:b"]["stream_cut_strikes"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let third = apply_transport_cut_strike(
            &mut payload,
            "id:c",
            Some("c"),
            None,
            &transport_metadata("host-c"),
            1,
            300.0,
            1002.0,
            "upstream-truncated-stream",
        );
        assert!(third.3.correlated_with.is_some());
        assert_eq!(payload["cooldowns"]["id:c"]["failures"], 0);
    }

    #[test]
    fn two_routes_on_one_host_still_park_independently() {
        let mut payload = Map::new();
        let first = apply_transport_cut_strike(
            &mut payload,
            "id:a",
            Some("a"),
            None,
            &transport_metadata("same-host"),
            1,
            300.0,
            1000.0,
            "upstream-truncated-stream",
        );
        let second = apply_transport_cut_strike(
            &mut payload,
            "id:b",
            Some("b"),
            None,
            &transport_metadata("same-host"),
            1,
            300.0,
            1001.0,
            "upstream-truncated-stream",
        );
        assert!(first.0);
        assert!(second.0);
        assert!(second.3.cleared.is_empty());
        assert!(second.3.correlated_with.is_none());
        assert_eq!(payload["cooldowns"]["id:a"]["failures"], 1);
        assert_eq!(payload["cooldowns"]["id:b"]["failures"], 1);
        assert!(
            payload["cooldowns"]["id:a"]
                .get("correlated_transport_cut")
                .is_none()
        );
    }

    #[test]
    fn a_stale_correlation_marker_is_forgotten() {
        let mut payload = Map::new();
        apply_transport_cut_strike(
            &mut payload,
            "id:a",
            Some("a"),
            None,
            &transport_metadata("host-a"),
            1,
            300.0,
            1000.0,
            "upstream-truncated-stream",
        );
        apply_transport_cut_strike(
            &mut payload,
            "id:b",
            Some("b"),
            None,
            &transport_metadata("host-b"),
            1,
            300.0,
            1001.0,
            "upstream-truncated-stream",
        );
        let stale = Value::Object(payload["cooldowns"]["id:b"].as_object().unwrap().clone());
        assert!(
            clean_cooldown_state(
                &stale,
                Some(1001.0 + TRANSPORT_CUT_CORRELATION_WINDOW_SECONDS + 1.0)
            )
            .is_none()
        );
        assert!(clean_cooldown_state(&stale, Some(1001.0)).is_some());
    }
}
