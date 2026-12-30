use crate::{config::Route, runtime::Runtime};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FAILURES: &str = "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES";
const SECONDS: &str = "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS";
const START_SECONDS: &str = "YOUNG_ROUTER_STREAM_START_TIMEOUT_COOLDOWN_SECONDS";
const ORDINARY_ENABLED: &str = "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_ORDINARY_ENABLED";
const COMPACTION_ENABLED: &str = "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_COMPACTION_ENABLED";
const FILE_ENV: &str = "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FILE";
const SAME_DEPLOYMENT_RETRIES: &str = "YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES";
static STATE_LOCK: Mutex<()> = Mutex::new(());

fn base_url_cooldown_key(api_base: &str) -> Option<String> {
    let canonical = crate::wire::canonical_base_url(api_base);
    if canonical.is_empty() {
        return None;
    }
    let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
    Some(format!("base:{}", &digest[..24]))
}

fn deployment_base_url_cooldown_key(route: &Route) -> Option<String> {
    base_url_cooldown_key(&route.base)
}

fn deployment_cooldown_filter_keys(route: &Route) -> Vec<String> {
    let mut keys = vec![format!("id:{}", route.id)];
    if let Some(base_key) = deployment_base_url_cooldown_key(route)
        && !keys.contains(&base_key)
    {
        keys.push(base_key);
    }
    keys
}

pub(super) fn route_cooldown_until(route: &Route, now: Instant) -> Option<Instant> {
    route
        .state
        .lock()
        .unwrap()
        .until
        .filter(|until| *until > now)
}

pub(super) fn route_is_cooling(route: &Route, now: Instant) -> bool {
    route_cooldown_until(route, now).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Policy {
    Error,
    Recovery,
    RecoveryCooldown,
}

impl Policy {
    pub(super) fn is_error(self) -> bool {
        self == Self::Error
    }
}

/// Per-request context for the cooldown trace family.  The original routes
/// these traces through the request's model group / request id / session, so
/// the recorder needs the request body the same way every other route trace
/// does.
pub(super) struct CooldownTrace<'a> {
    pub activity: &'a crate::activity::Activity,
    pub body: &'a serde_json::Value,
    /// The original `_trace_exception(exception)` summary for this attempt.
    /// Only set where the call site has real exception evidence; other paths
    /// keep the older `{"reason": ...}` fallback.
    pub exception: Option<serde_json::Value>,
}

fn emit_cooldown_trace(
    trace: Option<&CooldownTrace<'_>>,
    route: &Route,
    event: &str,
    fields: serde_json::Value,
) {
    let Some(trace) = trace else { return };
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    fields
        .entry("deployment_id".to_owned())
        .or_insert_with(|| serde_json::Value::String(route.id.clone()));
    fields.entry("route_key".to_owned()).or_insert_with(|| {
        route
            .info
            .get("route_key")
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    });
    trace.activity.record(
        "route-trace",
        super::codex_contract::route_trace(trace.body, event, serde_json::Value::Object(fields)),
    );
}

fn policy_name(policy: Policy) -> &'static str {
    match policy {
        Policy::Error => "error",
        Policy::Recovery => "recovery",
        Policy::RecoveryCooldown => "recovery_cooldown",
    }
}

pub(super) fn allows_poll(settings: &Runtime, status: u16, network: bool) -> bool {
    let (key, default) = if network {
        (
            "YOUNG_ROUTER_RECOVERY_POLICY_UNREACHABLE",
            Policy::RecoveryCooldown,
        )
    } else {
        match status {
            402 => (
                "YOUNG_ROUTER_RECOVERY_POLICY_BALANCE",
                Policy::RecoveryCooldown,
            ),
            429 => (
                "YOUNG_ROUTER_RECOVERY_POLICY_RATE_LIMIT",
                Policy::RecoveryCooldown,
            ),
            504 => (
                "YOUNG_ROUTER_RECOVERY_POLICY_STREAM_START_TIMEOUT",
                Policy::RecoveryCooldown,
            ),
            _ => (
                "YOUNG_ROUTER_RECOVERY_POLICY_SERVER",
                Policy::RecoveryCooldown,
            ),
        }
    };
    policy(settings, key, default) != Policy::Error
}

#[derive(Clone, Copy)]
pub(super) enum Failure {
    Unreachable,
    Server,
    RateLimit {
        closed_window: bool,
    },
    Balance,
    RequestError,
    StreamStart {
        heavy: bool,
        kind: StreamStartKind,
    },
    StreamIdle,
    HedgeLoss,
    #[allow(dead_code)]
    ItemCap,
    EmptyCompletion,
    RouteCut,
}

pub(super) fn stream_failure(
    error: &super::streaming_recovery::StreamChunkError,
    settings: &Runtime,
) -> Option<Failure> {
    match error.reason.as_str() {
        "upstream-truncated-stream" => Some(Failure::RouteCut),
        "upstream-status-429" | "upstream-temporary-text" => Some(Failure::RateLimit {
            closed_window: is_quota_window_rate_limit(
                error.status.unwrap_or_default(),
                &error.text.to_ascii_lowercase(),
                quota_reset_horizon_seconds(settings),
                None,
            ),
        }),
        reason
            if reason.starts_with("upstream-status-")
                && error.status.is_some_and(|status| status >= 500) =>
        {
            Some(Failure::Server)
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamStartKind {
    Dispatch,
    FirstFrame,
    NonTimeout,
}

fn enabled(settings: &Runtime, key: &str, default: bool) -> bool {
    settings.get(key).map_or(default, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    })
}

fn policy(settings: &Runtime, key: &str, default: Policy) -> Policy {
    match settings
        .get(key)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "error" => Policy::Error,
        "recovery" => Policy::Recovery,
        "recovery_cooldown" => Policy::RecoveryCooldown,
        _ => default,
    }
}

fn explicit_policy(settings: &Runtime, key: &str, default: Policy) -> Policy {
    match settings
        .explicit_get(key)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "error" => Policy::Error,
        "recovery" => Policy::Recovery,
        "recovery_cooldown" => Policy::RecoveryCooldown,
        _ => default,
    }
}

pub(super) fn same_deployment_retries(settings: &Runtime) -> usize {
    settings
        .get(SAME_DEPLOYMENT_RETRIES)
        .or_else(|| std::env::var(SAME_DEPLOYMENT_RETRIES).ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|value| value.clamp(0, 20) as usize)
        .unwrap_or(0)
}

fn state_path(settings: &Runtime) -> PathBuf {
    std::env::var_os(FILE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("LITELLM_RUNTIME_ROOT")
                .or_else(|| std::env::var_os("YOUNG_ROUTER_HOME"))
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| settings.directory().to_owned())
                .join(".litellm-runtime")
                .join("deployment-cooldowns.json")
        })
}

fn route_recovery_state_path(settings: &Runtime) -> PathBuf {
    if let Some(value) =
        std::env::var_os("YOUNG_ROUTER_ROUTE_RECOVERY_STATE_FILE").filter(|value| !value.is_empty())
    {
        return PathBuf::from(value);
    }
    if let Some(path) = crate::runtime_store::state::route_recovery_state_path() {
        return path;
    }
    settings
        .directory()
        .join(".litellm-runtime")
        .join("route-recovery-state.json")
}

/// The original identifies one in-flight recovery by its request id, then by
/// its session, and falls back to a process-local key.  The UI's Recovery tab
/// reads this document while the recovery stream is running and the row is
/// removed as soon as that stream delivers or terminates.
pub(super) fn route_recovery_key(
    request_id: Option<&str>,
    session: Option<&str>,
    model_group: &str,
) -> String {
    if let Some(request_id) = request_id.map(str::trim).filter(|value| !value.is_empty()) {
        return format!("request:{request_id}");
    }
    if let Some(session) = session.map(str::trim).filter(|value| !value.is_empty()) {
        return format!("session:{session}:model:{model_group}");
    }
    format!("process:{}:model:{model_group}", std::process::id())
}

pub(super) struct RouteRecoveryRecord<'a> {
    pub key: &'a str,
    pub status: &'a str,
    pub request_id: Option<&'a str>,
    pub session: Option<&'a str>,
    pub model_group: &'a str,
    pub attempt: u64,
    pub max_poll_seconds: f64,
    pub poll_interval_seconds: f64,
    pub attempt_timeout_seconds: Option<f64>,
    pub target_order: Option<f64>,
    pub elapsed_seconds: Option<f64>,
    pub remaining_poll_seconds: Option<f64>,
    pub status_code: u16,
    pub network: bool,
    pub route: Option<&'a Route>,
    pub cooldown_remaining_seconds: Option<f64>,
    pub cooldown_deployments: Option<Vec<serde_json::Value>>,
    pub request: Option<serde_json::Value>,
}

/// Write a recovery record with the original's full exception summary as well
/// as the text-aware diagnostic.
pub(super) fn upsert_route_recovery_with_details(
    settings: &Runtime,
    record: RouteRecoveryRecord<'_>,
    diagnostic: serde_json::Value,
    exception: Option<serde_json::Value>,
) -> Option<String> {
    let diagnostic = if diagnostic.is_null() {
        recovery_diagnostic(record.status_code, record.network)
    } else {
        diagnostic
    };
    let mut value = serde_json::Map::new();
    value.insert("key".into(), record.key.into());
    value.insert("status".into(), record.status.into());
    value.insert("pid".into(), i64::from(std::process::id()).into());
    if let Some(request_id) = record.request_id.filter(|value| !value.trim().is_empty()) {
        value.insert("request_id".into(), request_id.into());
    }
    if let Some(session) = record.session.filter(|value| !value.trim().is_empty()) {
        value.insert("session".into(), serde_json::json!({"id": session}));
    }
    value.insert("model_group".into(), record.model_group.into());
    value.insert("attempt".into(), record.attempt.into());
    value.insert("max_poll_seconds".into(), record.max_poll_seconds.into());
    value.insert(
        "poll_interval_seconds".into(),
        record.poll_interval_seconds.into(),
    );
    if let Some(timeout) = record.attempt_timeout_seconds {
        value.insert("attempt_timeout_seconds".into(), timeout.into());
    }
    if let Some(order) = record.target_order {
        value.insert("target_order".into(), order.into());
    }
    if let Some(seconds) = record.elapsed_seconds {
        value.insert(
            "elapsed_seconds".into(),
            ((seconds * 1000.0).round() / 1000.0).into(),
        );
    }
    if let Some(seconds) = record.remaining_poll_seconds {
        value.insert(
            "remaining_poll_seconds".into(),
            ((seconds.max(0.0) * 1000.0).round() / 1000.0).into(),
        );
    }
    let now = epoch();
    if let Some(remaining) = record.cooldown_remaining_seconds {
        value.insert("cooldown_until".into(), (now + remaining).into());
        value.insert("cooldown_remaining_seconds".into(), remaining.into());
    }
    if let Some(deployments) = record
        .cooldown_deployments
        .as_ref()
        .filter(|deployments| !deployments.is_empty())
    {
        value.insert(
            "cooldown_deployments".into(),
            serde_json::Value::Array(deployments.clone()),
        );
    }
    value.insert("diagnostic".into(), diagnostic);
    value.insert(
        "exception".into(),
        exception.unwrap_or_else(|| serde_json::json!({"status_code": record.status_code})),
    );
    if let Some(request) = record.request.as_ref() {
        value.insert("request".into(), request.clone());
    }
    if let Some(route) = record.route {
        value.insert("deployment_id".into(), route.id.clone().into());
        if let Some(route_key) = route.info["route_key"].as_str() {
            value.insert("route_key".into(), route_key.into());
        }
        if record.request.is_none() {
            value.insert(
                "request".into(),
                serde_json::json!({
                    "model": record.model_group,
                    "model_group": record.model_group,
                    "deployment_id": route.id,
                    "route_key": route.info["route_key"],
                }),
            );
        }
    }
    let path = route_recovery_state_path(settings);
    crate::runtime_store::state::upsert_route_recovery_state(&path, &value)
        .ok()
        .flatten()
}

/// The common shapes of the original `_recovery_diagnostic`: the recovery
/// pane reads all of `kind` / `title` / `detail` / `status_code`, not just a
/// bare kind.  Full text classification needs the response body, which this
/// record does not carry here; the status/network shapes cover the states
/// this record is written from.
fn recovery_diagnostic(status_code: u16, network: bool) -> serde_json::Value {
    let (kind, title, detail) = if network {
        (
            "network",
            "Network connection failed",
            "LiteLLM cannot currently reach the upstream service.",
        )
    } else {
        match status_code {
            401 | 403 => (
                "authentication",
                "Authentication rejected",
                "Check the provider API key and account permissions.",
            ),
            429 => (
                "rate_limit",
                "Rate limited",
                "The upstream is asking LiteLLM to wait before trying again.",
            ),
            408 | 504 => (
                "timeout",
                "Upstream timed out",
                "The upstream did not complete within the configured time.",
            ),
            500..=599 => (
                "unknown",
                "Upstream service unavailable",
                "The upstream returned a temporary server error.",
            ),
            _ => (
                "unknown",
                "Recovery is retrying",
                "LiteLLM is waiting for the upstream to become available.",
            ),
        }
    };
    serde_json::json!({"kind": kind, "title": title, "detail": detail, "status_code": status_code})
}

pub(super) fn quota_reset_horizon_seconds(settings: &Runtime) -> f64 {
    settings
        .get("YOUNG_ROUTER_QUOTA_RESET_COOLDOWN_HORIZON_SECONDS")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .map(|value| value.max(0.0))
        .unwrap_or(60.0)
}

/// The text-aware form of the original `_recovery_diagnostic`: the recovery
/// pane reads the exception message through its own branch order and wording,
/// so the gateway passes the upstream response bytes with the record.
pub(super) fn recovery_diagnostic_with_text(
    status_code: u16,
    network: bool,
    text: &str,
    quota_reset_horizon_seconds: f64,
    retry_after: Option<f64>,
) -> serde_json::Value {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let diagnostic = |kind: &str, title: &str, detail: &str| {
        let mut result = serde_json::json!({
            "kind": kind,
            "title": title,
            "detail": detail,
        });
        // A refusal by this router has no upstream HTTP status.
        if !matches!(kind, "local_gateway_auth" | "local_capacity") && status_code != 0 {
            result["status_code"] = status_code.into();
        }
        result
    };

    if super::reasoning_replay::is_local_gateway_auth_rejection(bytes) {
        return diagnostic(
            "local_gateway_auth",
            "This router rejected the client key",
            "The request never reached a provider: this gateway did not accept the caller's key. Change the client's key.",
        );
    }
    if super::trace_classifier::model_concurrency_limit(&lower) {
        return diagnostic(
            "local_capacity",
            "This router's concurrency limit",
            "Every route of this model was already serving as many requests at once as this installation allows, so the turn was not sent upstream. Nothing is broken at the provider; the turn waits for a running request to finish.",
        );
    }
    if super::trace_classifier::balance_error(&lower) {
        return diagnostic(
            "billing",
            "Billing or credit limit",
            "The upstream reported insufficient balance, quota, or credits.",
        );
    }
    if diagnostic_request_body_size_rejection(status_code, &lower) {
        return diagnostic(
            "request_size",
            "Request body too large",
            "An upstream refused this request body by size. Start a new task so the conversation sent upstream is smaller.",
        );
    }
    if super::trace_classifier::upstream_relay_capacity(&lower) {
        return diagnostic(
            "relay_capacity",
            "Upstream account pool unavailable",
            "The upstream has no available accounts or channels for this route.",
        );
    }
    if super::trace_classifier::upstream_model_unavailable(status_code, &lower) {
        return diagnostic(
            "upstream_model_unavailable",
            "Upstream model temporarily unavailable",
            "The upstream reported that this route cannot currently serve the model.",
        );
    }
    if super::trace_classifier::upstream_channel_refused(&lower) {
        return diagnostic(
            "upstream_channel_refused",
            "The station's upstream channel refused",
            "The station behind this route answered with its own upstream error: the channel it selected refused the turn. The route's key was accepted, and the next attempt may reach another channel, so this route is not parked.",
        );
    }
    if super::trace_classifier::upstream_queue_wait(&lower) {
        let detail = match super::trace_details::retry_after_seconds(text) {
            Some(seconds) => format!(
                "The upstream accepted the route's credential and put this model in its own queue; it stated a {} s wait before the next attempt. Nothing is broken at this route and no account needs signed in again.",
                format_g(seconds)
            ),
            None => "The upstream accepted the route's credential and put this model in its own queue; it stated no wait for the next attempt. Nothing is broken at this route and no account needs signed in again.".to_owned(),
        };
        return diagnostic("upstream_queued", "The upstream queued this model", &detail);
    }
    if super::trace_classifier::upstream_account_restricted(&lower) {
        return diagnostic(
            "account_restricted",
            "Upstream account restricted",
            "The upstream refused the account behind this route, so the route is parked and another route answers.",
        );
    }
    if super::trace_classifier::upstream_client_version_rejected(&lower) {
        return diagnostic(
            "upstream_client_outdated",
            "Upstream route client out of date",
            "The route's own channel runs a client too old to serve this model, so the route is parked and another route answers.",
        );
    }
    if super::trace_classifier::upstream_model_unpriced(&lower) {
        return diagnostic(
            "upstream_model_unpriced",
            "Upstream model has no price configured",
            "The station behind this route refuses this model because its administrator has not priced it, so the route is parked and another route answers.",
        );
    }
    if super::trace_classifier::upstream_tool_history_rejected(&lower) {
        return diagnostic(
            "tool_history_rejected",
            "Replayed tool records incomplete",
            "The upstream refused this replay because a tool call has no matching output. Start a new task after the interrupted tool call so the history sent upstream is complete.",
        );
    }
    if super::reasoning_replay::is_encrypted_replay_refused(status_code, bytes) {
        return diagnostic(
            "encrypted_replay_refused",
            "Encrypted history unreadable",
            "The route's upstream account did not mint this conversation's encrypted reasoning or subagent messages, so it cannot decrypt them. Another route that did mint them answers the same history; start a new task if none can.",
        );
    }
    if matches!(status_code, 401 | 403)
        || [
            "authentication",
            "unauthorized",
            "api key",
            "invalid key",
            "permission denied",
            "access denied",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return diagnostic(
            "authentication",
            "Authentication rejected",
            "Check the provider API key and account permissions.",
        );
    }
    if !network
        && super::trace_classifier::upstream_truncated_stream(&lower)
        && !super::trace_classifier::upstream_network_connectivity(&lower)
    {
        return diagnostic(
            "truncated_stream",
            "Upstream cut the response short",
            "The upstream closed this response before it finished writing it, so the route is parked and another route answers.",
        );
    }
    if network
        || (!super::trace_classifier::ssl_verification_error(&lower)
            && super::trace_classifier::upstream_network_connectivity(&lower))
    {
        return diagnostic(
            "network",
            "Network connection failed",
            "LiteLLM cannot currently reach the upstream service.",
        );
    }
    if status_code == 429
        || [
            "rate limit",
            "too many requests",
            "concurrency limit",
            "retry later",
            "try again later",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        if is_quota_window_rate_limit(
            status_code,
            &lower,
            quota_reset_horizon_seconds,
            retry_after,
        ) {
            return diagnostic(
                "rate_limit_window",
                "Rate limit window closed",
                "The upstream named a reset beyond the retry horizon, so this route is parked until that window closes instead of being retried first on every request.",
            );
        }
        return diagnostic(
            "rate_limit",
            "Rate limited",
            "The upstream is asking LiteLLM to wait before trying again.",
        );
    }
    if matches!(status_code, 408 | 504) || diagnostic_timeout_text(&lower) {
        return diagnostic(
            "timeout",
            "Upstream timed out",
            "The upstream did not complete within the configured time.",
        );
    }
    if super::trace_classifier::no_deployments_available(&lower) {
        return diagnostic(
            "unknown",
            "No healthy route",
            "No configured upstream route is currently available.",
        );
    }
    if status_code >= 500 {
        return diagnostic(
            "unknown",
            "Upstream service unavailable",
            "The upstream returned a temporary server error.",
        );
    }
    diagnostic(
        "unknown",
        "Recovery is retrying",
        "LiteLLM is waiting for the upstream to become available.",
    )
}

fn diagnostic_request_body_size_rejection(status_code: u16, lower: &str) -> bool {
    if status_code == 413 {
        return !super::trace_classifier::upstream_request_body_capacity(status_code, lower);
    }
    if status_code != 400 {
        return false;
    }
    if super::trace_classifier::upstream_request_body_capacity(status_code, lower)
        || super::trace_details::context_size_error(lower)
    {
        return false;
    }
    super::trace_details::request_body_size_rejection(status_code, lower)
}

fn diagnostic_timeout_text(lower: &str) -> bool {
    if [
        "timeout",
        "timed out",
        "time out",
        "deadline exceeded",
        "deadline_exceeded",
        "upstream request timeout",
        "stream start timeout",
        "stream idle timeout",
        "without the first stream event",
        "without a new chunk",
        "all channels",
        "all upstreams",
        "所有渠道",
        "均失败",
        "超时",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return true;
    }
    static DURATION_AFTER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if DURATION_AFTER
        .get_or_init(|| regex::Regex::new(r"\b(?:after|within|in)\s+\d+(?:\.\d+)?\s*s\b").unwrap())
        .is_match(lower)
    {
        return true;
    }
    static DURATION_WAIT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    DURATION_WAIT
        .get_or_init(|| regex::Regex::new(r"\b\d+(?:\.\d+)?\s*(?:seconds?|secs?)\b").unwrap())
        .is_match(lower)
        && ["wait", "waiting", "timeout", "timed out", "deadline"]
            .iter()
            .any(|marker| lower.contains(marker))
}

fn format_g(seconds: f64) -> String {
    // Python's default g format uses six significant digits.
    let scientific = format!("{seconds:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exponent = exponent.parse::<i32>().unwrap();
    if !(-4..6).contains(&exponent) {
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{mantissa}e{exponent:+03}");
    }
    let digits = (5 - exponent) as usize;
    let fixed = format!("{seconds:.digits$}");
    if digits == 0 {
        fixed
    } else {
        fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

pub(super) fn is_quota_window_rate_limit(
    status_code: u16,
    lower: &str,
    horizon: f64,
    retry_after: Option<f64>,
) -> bool {
    if status_code != 429 {
        return false;
    }
    quota_reset_seconds(lower, retry_after).is_some_and(|reset| reset > horizon)
}

fn quota_reset_seconds(lower: &str, retry_after: Option<f64>) -> Option<f64> {
    const MARKERS: &[&str] = &[
        "reset at",
        "resets at",
        "will reset at",
        "reset on",
        "resets on",
        "reset time",
        "reset in",
        "resets in",
        "will reset in",
        "quota resets",
        "usage resets",
        "usage will reset",
        "limit resets",
        "limit will reset",
        "available again at",
        "available again in",
        "try again at",
        "try again in",
        "retry at",
        "available after",
    ];
    if !MARKERS.iter().any(|marker| lower.contains(marker)) {
        return None;
    }
    if let Some(seconds) = quota_reset_absolute_seconds(lower) {
        return Some(seconds);
    }
    static RELATIVE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if let Some(captures) = RELATIVE
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)(?:reset|resets|available\s+again|try\s+again|retry)\s*(?:at|in|after|on)?\s*[:=]?\s*(\d+(?:\.\d+)?)\s*(seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h)\b",
            )
            .unwrap()
        })
        .captures(lower)
        && let Some(value) = captures.get(1).and_then(|m| m.as_str().parse::<f64>().ok())
    {
        let unit = captures.get(2).map(|m| m.as_str()).unwrap_or("");
        let multiplier = if unit.starts_with('h') {
            3600.0
        } else if unit.starts_with('m') {
            60.0
        } else {
            1.0
        };
        let seconds = value * multiplier;
        if seconds.is_finite() && seconds >= 0.0 {
            return Some(seconds);
        }
    }
    // An explicit reset in the body precedes the HTTP header, which in turn
    // precedes free-form retry prose. A header alone does not name a reset.
    retry_after.or_else(|| parse_retry_after_seconds(lower))
}

pub(super) fn retry_after_header(headers: &axum::http::HeaderMap) -> Option<f64> {
    let value = headers
        .get(axum::http::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    parse_retry_after_seconds(&value.trim().to_ascii_lowercase())
}

fn parse_retry_after_seconds(lower: &str) -> Option<f64> {
    if let Ok(seconds) = lower.trim().parse::<f64>() {
        return (seconds >= 0.0 && seconds.is_finite()).then_some(seconds);
    }
    static RETRY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let captures = RETRY.get_or_init(|| {
        regex::Regex::new(r"(?:retry-after|retry\s+after|retry\s+again\s+in|try\s+again\s+in)\s*[:=]?\s*(\d+(?:\.\d+)?)\s*(seconds?|secs?|s|minutes?|mins?|m)?").unwrap()
    }).captures(lower)?;
    let delay = captures[1].parse::<f64>().ok()?;
    let minutes = captures
        .get(2)
        .is_some_and(|unit| unit.as_str().starts_with('m'));
    let seconds = if minutes { delay * 60.0 } else { delay };
    seconds.is_finite().then_some(seconds)
}

fn quota_reset_absolute_seconds(text: &str) -> Option<f64> {
    static ABSOLUTE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let captures = ABSOLUTE
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)(\d{4})-(\d{2})-(\d{2})[ tT]+(\d{1,2}):(\d{2})(?::(\d{2}))?\s*(utc|gmt|z)?\s*([+-]\s*\d{1,2}(?::?\d{2})?)?",
            )
            .unwrap()
        })
        .captures(text)?;
    let number = |index: usize| {
        captures
            .get(index)
            .and_then(|m| m.as_str().parse::<u32>().ok())
    };
    let hour = number(4)?;
    let minute = number(5)?;
    let second = captures
        .get(6)
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .unwrap_or(0);
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let year = number(1)?;
    if year == 0 {
        return None;
    }
    let date = chrono::NaiveDate::from_ymd_opt(year as i32, number(2)?, number(3)?)?;
    let time = chrono::NaiveTime::from_hms_opt(hour, minute, second)?;
    let offset = captures
        .get(8)
        .map(|m| m.as_str().replace(' ', ""))
        .and_then(|value| {
            let sign = if value.starts_with('-') { -1 } else { 1 };
            let digits = value.trim_start_matches(['+', '-']);
            let (hours, minutes) = if let Some((hours, minutes)) = digits.split_once(':') {
                (hours.parse::<i32>().ok()?, minutes.parse::<i32>().ok()?)
            } else if digits.len() > 2 {
                (
                    digits[..digits.len() - 2].parse::<i32>().ok()?,
                    digits[digits.len() - 2..].parse::<i32>().ok()?,
                )
            } else {
                (digits.parse::<i32>().ok()?, 0)
            };
            chrono::FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
        })
        .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap());
    let stamp = date.and_time(time).and_local_timezone(offset).single()?;
    let remaining = stamp.with_timezone(&chrono::Utc) - chrono::Utc::now();
    Some(remaining.as_seconds_f64().max(0.0))
}

pub(super) fn touch_route_recovery(settings: &Runtime, key: &str) {
    let path = route_recovery_state_path(settings);
    let _ = crate::runtime_store::state::touch_route_recovery_state(&path, key);
}

pub(super) fn clear_route_recovery(settings: &Runtime, key: Option<&str>) {
    if let Some(key) = key {
        let path = route_recovery_state_path(settings);
        let _ = crate::runtime_store::state::remove_route_recovery_state(&path, key);
    }
}

/// The deployment rows a cooldown wait names, in the shape the original
/// `_deployment_cooldown_trace_entry` uses.  The recovery pane reads them to
/// explain why a poll is waiting and which route's cooldown it is.
pub(super) fn cooldown_deployment_trace_entries(
    routes: &[&Route],
    now: Instant,
) -> Vec<serde_json::Value> {
    let unix_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    routes
        .iter()
        .filter_map(|route| {
            let health = route.state.lock().unwrap();
            let until = health.until.filter(|until| *until > now)?;
            let remaining = until.saturating_duration_since(now).as_secs_f64();
            let mut entry = super::trace_details::deployment(route, None);
            if let Some(object) = entry.as_object_mut() {
                object.insert(
                    "cooldown_key".into(),
                    serde_json::Value::String(
                        health
                            .cooldown_key
                            .clone()
                            .unwrap_or_else(|| format!("id:{}", route.id)),
                    ),
                );
                object.insert("cooldown_failures".into(), health.failed.into());
                object.insert("network_failure".into(), health.network_failure.into());
                if let Some(scope) = &health.cooldown_scope {
                    object.insert("cooldown_scope".into(), scope.clone().into());
                }
                object.insert(
                    "cooldown_remaining_seconds".into(),
                    ((remaining * 1000.0).round() / 1000.0).into(),
                );
                object.insert(
                    "cooldown_until".into(),
                    (((unix_now + remaining) * 1000.0).round() / 1000.0).into(),
                );
            }
            Some(entry)
        })
        .collect()
}

fn epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn cooldown_until_value(state: &serde_json::Value) -> f64 {
    state["cooldown_until"]
        .as_f64()
        .or_else(|| state["cooldown_until"].as_str()?.parse().ok())
        .unwrap_or_default()
}

fn matching_cooldowns<'a>(
    cooldowns: &'a serde_json::Map<String, serde_json::Value>,
    route: &Route,
) -> Vec<(String, &'a serde_json::Value)> {
    let mut matches = Vec::new();
    let id_key = format!("id:{}", route.id);
    for key in deployment_cooldown_filter_keys(route) {
        if let Some(state) = cooldowns.get(&key) {
            matches.push((key, state));
        } else if key == id_key
            && let Some((legacy_key, state)) = cooldowns
                .iter()
                .find(|(_, state)| state["deployment_id"].as_str() == Some(route.id.as_str()))
        {
            matches.push((legacy_key.clone(), state));
        }
    }
    matches
}

fn project_saved_cooldowns(
    health: &mut crate::config::Health,
    cooldowns: &serde_json::Map<String, serde_json::Value>,
    route: &Route,
    wall: f64,
    now: Instant,
) {
    let matches = matching_cooldowns(cooldowns, route);
    if matches.is_empty() {
        return;
    }
    let active = matches
        .iter()
        .filter_map(|(key, state)| {
            let until = cooldown_until_value(state);
            (until > wall).then_some((key, *state, until))
        })
        .min_by(|left, right| left.2.total_cmp(&right.2));
    if let Some((key, state, until)) = active {
        health.until = Some(now + Duration::from_secs_f64(until - wall));
        health.failed = state["failures"].as_u64().unwrap_or_default() as u32;
        health.network_failure = state["network_failure"].as_bool().unwrap_or(false);
        health.cooldown_key = Some(key.clone());
        health.cooldown_scope = state["cooldown_scope"]
            .as_str()
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .map(str::to_owned);
        return;
    }
    if matches
        .iter()
        .any(|(_, state)| cooldown_until_value(state) > 0.0)
    {
        health.failed = 0;
        health.until = None;
        health.network_failure = false;
        health.cooldown_key = None;
        health.cooldown_scope = None;
        return;
    }
    health.failed = health.failed.max(
        matches
            .iter()
            .map(|(_, state)| state["failures"].as_u64().unwrap_or_default() as u32)
            .max()
            .unwrap_or_default(),
    );
    health.network_failure = matches
        .iter()
        .any(|(_, state)| state["network_failure"].as_bool().unwrap_or(false));
    if health.until.is_none_or(|until| until <= now) {
        health.until = None;
        if let Some((key, state)) = matches.first() {
            health.cooldown_key = Some(key.clone());
            health.cooldown_scope = state["cooldown_scope"]
                .as_str()
                .map(str::trim)
                .filter(|scope| !scope.is_empty())
                .map(str::to_owned);
        }
    }
}

fn ensure_initialized(path: &Path) -> Option<serde_json::Value> {
    let now = epoch();
    crate::runtime_store::update_document(path, |document| {
        crate::runtime_store::state::prune_cooldowns(document, now);
        serde_json::Value::Object(document.clone())
    })
    .ok()
}

fn sync_saved(state: &serde_json::Value, route: &Route, now: f64) {
    let Some(cooldowns) = state["cooldowns"].as_object() else {
        return;
    };
    let mut health = route.state.lock().unwrap();
    if matching_cooldowns(cooldowns, route).is_empty() {
        health.failed = 0;
        health.until = None;
        health.network_failure = false;
        health.cooldown_key = None;
        health.cooldown_scope = None;
        return;
    }
    project_saved_cooldowns(&mut health, cooldowns, route, now, Instant::now());
}

pub(super) fn sync_all(settings: &Runtime, routes: &[Route]) {
    let path = state_path(settings);
    let _guard = STATE_LOCK.lock().unwrap();
    let Some(state) = ensure_initialized(&path) else {
        return;
    };
    let now = epoch();
    for route in routes {
        sync_saved(&state, route, now);
    }
}

pub(super) fn clear(
    settings: &Runtime,
    routes: &[Route],
    route: &Route,
    trace: Option<&CooldownTrace<'_>>,
) {
    let path = state_path(settings);
    let _guard = STATE_LOCK.lock().unwrap();
    let now = epoch();
    let base_key = deployment_base_url_cooldown_key(route);
    let mut cleared_states: Vec<(String, i64)> = Vec::new();
    let outcome = crate::runtime_store::update_document(&path, |state| {
        let mut keys: Vec<String> = state["cooldowns"]
            .as_object()
            .into_iter()
            .flat_map(|cooldowns| cooldowns.iter())
            .filter(|(key, value)| {
                key.as_str() == format!("id:{}", route.id)
                    || value["deployment_id"].as_str() == Some(route.id.as_str())
            })
            .map(|(key, _)| key.clone())
            .collect();
        if let Some(base_key) = &base_key
            && !keys.contains(base_key)
        {
            keys.push(base_key.clone());
        }
        let snapshot: Vec<(String, i64)> = keys
            .iter()
            .filter_map(|key| {
                let entry = state["cooldowns"]
                    .get(key)
                    .and_then(serde_json::Value::as_object)?;
                Some((
                    key.clone(),
                    entry
                        .get("failures")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0),
                ))
            })
            .collect();
        let result = crate::runtime_store::state::clear_cooldowns_after_success(state, &keys, now);
        for (key, failures) in snapshot {
            if state["cooldowns"].get(&key).is_none() {
                cleared_states.push((key, failures));
            }
        }
        result
    })
    .ok();
    let (_, remaining) = match outcome {
        Some(result) => result,
        None => {
            // The original falls back to its in-process cooldown map when the
            // shared transaction fails (``_deployment_cooldown_update_shared``
            // returns None).  A success still clears this attempt's route from
            // the per-route health the candidate filter reads.
            let mut health = route.state.lock().unwrap();
            let active = health.until.is_some_and(|until| until > Instant::now());
            let failures = i64::from(health.failed);
            if active || failures > 0 {
                cleared_states.push((
                    health
                        .cooldown_key
                        .clone()
                        .unwrap_or_else(|| format!("id:{}", route.id)),
                    failures,
                ));
            }
            health.failed = 0;
            health.until = None;
            health.network_failure = false;
            health.cooldown_key = None;
            health.cooldown_scope = None;
            (active, 0)
        }
    };
    if let Some(base_key) = &base_key {
        for other in routes.iter().filter(|other| other.id != route.id) {
            if deployment_base_url_cooldown_key(other).as_deref() != Some(base_key.as_str()) {
                continue;
            }
            let mut health = other.state.lock().unwrap();
            if health.cooldown_key.as_deref() == Some(base_key.as_str()) {
                health.failed = 0;
                health.until = None;
                health.network_failure = false;
                health.cooldown_key = None;
                health.cooldown_scope = None;
            }
        }
    }
    if let Some(trace) = trace
        && !cleared_states.is_empty()
    {
        let cooldown_keys: Vec<serde_json::Value> = cleared_states
            .iter()
            .map(|(key, _)| serde_json::Value::String(key.clone()))
            .collect();
        let (first_key, failures) = &cleared_states[0];
        emit_cooldown_trace(
            Some(trace),
            route,
            "deployment_cooldown_cleared",
            serde_json::json!({
                "cooldown_key": first_key,
                "cooldown_keys": cooldown_keys,
                "failures": failures,
            }),
        );
    }
    let mut health = route.state.lock().unwrap();
    if remaining == 0 {
        health.failed = 0;
        health.until = None;
        health.network_failure = false;
        health.cooldown_key = None;
        health.cooldown_scope = None;
    } else if !health.until.is_some_and(|until| until > Instant::now()) {
        health.failed = remaining.max(0) as u32;
        health.until = None;
        health.network_failure = false;
        health.cooldown_key = None;
        health.cooldown_scope = None;
    }
}

fn failure_reason_name(failure: Failure) -> &'static str {
    match failure {
        Failure::Unreachable => "network",
        Failure::Server => "server",
        Failure::RateLimit { .. } => "rate_limit",
        Failure::Balance => "balance",
        Failure::RequestError => "request_error",
        Failure::StreamStart { .. } => "stream_start_timeout",
        Failure::StreamIdle => "stream_idle_timeout",
        Failure::HedgeLoss => "hedge_loss",
        Failure::ItemCap => "item_cap",
        Failure::EmptyCompletion => "empty_completion",
        Failure::RouteCut => "upstream-truncated-stream",
    }
}

pub(super) fn record_idle_timeout(
    app: &crate::Shared,
    route_id: &str,
    body: &serde_json::Value,
    compact: bool,
) -> Policy {
    let cfg = app.config.read().unwrap().clone();
    let Some(route) = cfg.routes.iter().find(|route| route.id == route_id) else {
        return policy(
            &app.settings,
            "YOUNG_ROUTER_RECOVERY_POLICY_STREAM_IDLE_TIMEOUT",
            Policy::Recovery,
        );
    };
    record(
        &app.settings,
        route,
        Failure::StreamIdle,
        compact,
        cfg.group_deployment_count(&route.name),
        Some(&CooldownTrace {
            activity: &app.activity,
            body,
            exception: None,
        }),
    )
}

pub(super) fn record(
    settings: &Runtime,
    route: &Route,
    failure: Failure,
    compaction: bool,
    group_deployments: usize,
    trace: Option<&CooldownTrace<'_>>,
) -> Policy {
    let (policy, seconds_key, threshold) = match failure {
        Failure::Unreachable => (
            policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_UNREACHABLE",
                Policy::RecoveryCooldown,
            ),
            SECONDS,
            None,
        ),
        Failure::Server => (
            policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_SERVER",
                Policy::RecoveryCooldown,
            ),
            SECONDS,
            None,
        ),
        Failure::RateLimit { closed_window } => {
            let configured = policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_RATE_LIMIT",
                Policy::RecoveryCooldown,
            );
            let effective = if closed_window && configured == Policy::Recovery {
                Policy::RecoveryCooldown
            } else {
                configured
            };
            (effective, SECONDS, None)
        }
        Failure::Balance => (
            policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_BALANCE",
                Policy::RecoveryCooldown,
            ),
            SECONDS,
            None,
        ),
        Failure::RequestError => (
            explicit_policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR",
                Policy::RecoveryCooldown,
            ),
            SECONDS,
            None,
        ),
        Failure::StreamStart { heavy, kind } => (
            policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_STREAM_START_TIMEOUT",
                Policy::RecoveryCooldown,
            ),
            if heavy { START_SECONDS } else { SECONDS },
            (matches!(kind, StreamStartKind::FirstFrame)
                || (heavy && matches!(kind, StreamStartKind::Dispatch)))
            .then_some(1),
        ),
        Failure::StreamIdle => {
            let idle = policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_STREAM_IDLE_TIMEOUT",
                Policy::Recovery,
            );
            // Direct errors apply even when cooldown recording is disabled.
            if idle != Policy::RecoveryCooldown {
                return idle;
            }
            (idle, SECONDS, None)
        }
        Failure::HedgeLoss => (
            policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_STREAM_START_TIMEOUT",
                Policy::RecoveryCooldown,
            ),
            SECONDS,
            Some(
                settings
                    .get("YOUNG_ROUTER_HEAD_HEDGE_ABANDONED_FAILURES")
                    .and_then(|value| value.trim().parse::<u32>().ok())
                    .unwrap_or(2),
            ),
        ),
        Failure::ItemCap => (
            policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_SERVER",
                Policy::RecoveryCooldown,
            ),
            SECONDS,
            None,
        ),
        Failure::RouteCut => (
            policy(
                settings,
                "YOUNG_ROUTER_RECOVERY_POLICY_SERVER",
                Policy::RecoveryCooldown,
            ),
            SECONDS,
            Some(1),
        ),
        // The route finished its own turn without an answer.  Charging that
        // to the route is what a max_output_tokens probe would turn into a
        // cooldown for every other request; decline the cooldown entirely.
        Failure::EmptyCompletion => (Policy::Recovery, SECONDS, None),
    };
    let failure_reason = failure_reason_name(failure);
    let exception_detail = trace
        .and_then(|trace| trace.exception.clone())
        .unwrap_or_else(|| serde_json::json!({"reason": failure_reason}));
    // The original gate order is cooldown_enabled(), then the request-class
    // recording switch, then the exception policy.  The reason recorded on a
    // declined attempt depends on that order.
    let enabled_threshold = settings
        .get(FAILURES)
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(2);
    let enabled_seconds = settings
        .get(SECONDS)
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.)
        .unwrap_or(300.);
    if enabled_threshold == 0 || enabled_seconds <= 0.0 {
        emit_cooldown_trace(
            trace,
            route,
            "deployment_cooldown_declined",
            serde_json::json!({"reason": "cooldown_disabled", "exception": exception_detail.clone()}),
        );
        return Policy::Recovery;
    }
    let recording_enabled = if compaction {
        enabled(settings, COMPACTION_ENABLED, false)
    } else {
        enabled(settings, ORDINARY_ENABLED, true)
    };
    if !recording_enabled {
        emit_cooldown_trace(
            trace,
            route,
            "deployment_cooldown_declined",
            serde_json::json!({"reason": "recording_disabled_for_request_class", "exception": exception_detail.clone()}),
        );
        return Policy::Recovery;
    }
    if policy != Policy::RecoveryCooldown {
        let reason = if matches!(failure, Failure::EmptyCompletion) {
            "empty_completion_is_not_a_route_failure".to_string()
        } else {
            format!("policy:{}", policy_name(policy))
        };
        emit_cooldown_trace(
            trace,
            route,
            "deployment_cooldown_declined",
            serde_json::json!({"reason": reason, "exception": exception_detail.clone()}),
        );
        return policy;
    }
    let threshold = threshold.unwrap_or_else(|| {
        settings
            .get(FAILURES)
            .and_then(|value| value.trim().parse::<u32>().ok())
            .unwrap_or(2)
    });
    let seconds = settings
        .get(seconds_key)
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.)
        .unwrap_or(300.);
    if threshold == 0 || seconds <= 0.0 {
        emit_cooldown_trace(
            trace,
            route,
            "deployment_cooldown_declined",
            serde_json::json!({"reason": "cooldown_disabled", "exception": exception_detail.clone()}),
        );
        return Policy::Recovery;
    }
    if group_deployments == 1
        && matches!(
            failure,
            Failure::StreamStart {
                kind: StreamStartKind::Dispatch | StreamStartKind::FirstFrame,
                ..
            }
        )
    {
        // A sole route has no sibling to hand the next attempt to; parking it
        // would empty the group until the whole cooldown expires.  Leave its
        // failure count and persisted cooldown state untouched.
        emit_cooldown_trace(
            trace,
            route,
            "deployment_cooldown_declined",
            serde_json::json!({"reason": "only_route_of_model_group", "exception": exception_detail.clone()}),
        );
        return Policy::RecoveryCooldown;
    }
    let _guard = STATE_LOCK.lock().unwrap();
    let now = Instant::now();
    let wall = epoch();
    let network_failure = matches!(failure, Failure::Unreachable);
    let base_url_cooldown_key = if network_failure {
        deployment_base_url_cooldown_key(route)
    } else {
        None
    };
    let deployment_key = format!("id:{}", route.id);
    let mut cooldown_keys = vec![deployment_key.clone()];
    if let Some(base_key) = &base_url_cooldown_key {
        cooldown_keys.push(base_key.clone());
    }
    let mut processing_keys = Vec::with_capacity(cooldown_keys.len());
    if let Some(base_key) = &base_url_cooldown_key {
        processing_keys.push(base_key.clone());
    }
    processing_keys.push(deployment_key.clone());
    let strike = match failure {
        Failure::HedgeLoss => crate::runtime_store::state::CooldownStrike::HedgeLoss,
        Failure::ItemCap => crate::runtime_store::state::CooldownStrike::ItemCap,
        _ => crate::runtime_store::state::CooldownStrike::Ordinary,
    };
    let mut metadata = serde_json::Map::new();
    metadata.insert("model_group".into(), route.name.clone().into());
    if !route.custom_provider.is_empty() {
        metadata.insert("provider".into(), route.custom_provider.clone().into());
    }
    metadata.insert("upstream_model".into(), route.upstream.clone().into());
    if let Ok(url) = reqwest::Url::parse(&route.base)
        && let Some(host) = url.host_str()
    {
        metadata.insert("api_base_host".into(), host.into());
    }
    metadata.insert("deployment_order".into(), route.order.into());
    let mut base_metadata = metadata.clone();
    if base_url_cooldown_key.is_some() {
        base_metadata.insert("cooldown_scope".into(), "base_url".into());
    }
    let path = state_path(settings);
    let mut transport_cut_outcome = None;
    let mut saved_cooldowns = None;
    let mut started_entries: Vec<(String, i64, f64)> = Vec::new();
    let persisted = crate::runtime_store::update_document(&path, |document| {
        let result = if matches!(failure, Failure::RouteCut) {
            let (started, failures, until, outcome) =
                crate::runtime_store::state::apply_transport_cut_strike(
                    document,
                    &deployment_key,
                    Some(&route.id),
                    route.info["route_key"].as_str(),
                    &metadata,
                    threshold,
                    seconds,
                    wall,
                    failure_reason,
                );
            if started {
                started_entries.push((deployment_key.clone(), failures, until));
            }
            transport_cut_outcome = Some(outcome);
            (started, failures, until)
        } else {
            let mut deployment_result = None;
            for key in &processing_keys {
                // The base-URL entry is processed first.  Once it owns the
                // active park, each deployment still records its own strike
                // tally, but must not publish a duplicate cooldown row.
                let base_is_cooled = base_url_cooldown_key.as_ref().is_some_and(|base_key| {
                    base_key != key
                        && document["cooldowns"]
                            .get(base_key)
                            .and_then(|state| state.get("cooldown_until"))
                            .and_then(serde_json::Value::as_f64)
                            .is_some_and(|until| until > wall)
                });
                let key_threshold = if base_is_cooled { 0 } else { threshold };
                let key_metadata = if base_url_cooldown_key.as_deref() == Some(key.as_str()) {
                    &base_metadata
                } else {
                    &metadata
                };
                let outcome = crate::runtime_store::state::apply_cooldown_strike(
                    document,
                    key,
                    Some(&route.id),
                    route.info["route_key"].as_str(),
                    key_metadata,
                    strike,
                    key_threshold,
                    seconds,
                    wall,
                    network_failure,
                    failure_reason,
                );
                if outcome.0 {
                    started_entries.push((key.clone(), outcome.1, outcome.2));
                }
                if key == &deployment_key {
                    deployment_result = Some(outcome);
                }
            }
            deployment_result.expect("deployment cooldown key is always processed")
        };
        saved_cooldowns = document
            .get("cooldowns")
            .and_then(serde_json::Value::as_object)
            .cloned();
        result
    })
    .ok();
    let mut health = route.state.lock().unwrap();
    if health.until.is_some_and(|until| until <= now) {
        health.until = None;
        health.failed = 0;
        health.network_failure = false;
        health.cooldown_key = None;
        health.cooldown_scope = None;
    }
    if let Some(cooldowns) = saved_cooldowns.as_ref() {
        project_saved_cooldowns(&mut health, cooldowns, route, wall, now);
    } else {
        started_entries.clear();
        health.network_failure = network_failure;
        if let Some((_started, failures, cooldown_until)) = persisted {
            health.failed = failures.max(0) as u32;
            if cooldown_until > wall {
                health.until = Some(now + Duration::from_secs_f64(cooldown_until - wall));
                health.cooldown_key = Some(deployment_key.clone());
            }
        } else {
            let before_until = health.until;
            health.failed = health.failed.saturating_add(1);
            if health.failed >= threshold && seconds > 0. {
                health.until = Some(now + Duration::from_secs_f64(seconds));
                health.cooldown_key = Some(deployment_key.clone());
                if health.until != before_until {
                    started_entries.push((
                        deployment_key.clone(),
                        health.failed as i64,
                        wall + seconds,
                    ));
                }
            }
        }
    }
    drop(health);
    if let Some((started_key, failures, cooldown_until)) = started_entries.first() {
        let remaining = ((cooldown_until - wall).max(0.0) * 1000.0).round() / 1000.0;
        let started_keys: Vec<serde_json::Value> = started_entries
            .iter()
            .map(|(key, _, _)| serde_json::Value::String(key.clone()))
            .collect();
        emit_cooldown_trace(
            trace,
            route,
            "deployment_cooldown_started",
            serde_json::json!({
                "cooldown_key": started_key,
                "cooldown_keys": cooldown_keys,
                "cooldown_started_keys": started_keys,
                "failures": failures,
                "failure_threshold": threshold,
                "cooldown_seconds": seconds,
                "cooldown_remaining_seconds": remaining,
                "exception": exception_detail,
            }),
        );
    }
    if let Some(outcome) = transport_cut_outcome.as_ref() {
        if !outcome.cleared.is_empty() {
            let cleared_keys: Vec<serde_json::Value> = outcome
                .cleared
                .iter()
                .map(|(cleared_key, _)| serde_json::Value::String(cleared_key.clone()))
                .collect();
            let (cleared_key, cleared_state) = &outcome.cleared[0];
            emit_cooldown_trace(
                trace,
                route,
                "deployment_cooldown_cleared",
                serde_json::json!({
                    "cooldown_key": cleared_key,
                    "cooldown_keys": cleared_keys,
                    "failures": cleared_state.get("failures"),
                    "reason": "correlated_transport_cut",
                    "correlated_with": metadata.get("api_base_host"),
                    "deployment_id": cleared_state.get("deployment_id").cloned().unwrap_or_else(|| serde_json::Value::String(route.id.clone())),
                    "route_key": cleared_state.get("route_key").cloned().unwrap_or_else(|| route.info["route_key"].clone()),
                }),
            );
        }
        if let Some(correlated) = outcome.correlated_with.as_ref() {
            emit_cooldown_trace(
                trace,
                route,
                "deployment_cooldown_declined",
                serde_json::json!({"reason": format!("correlated_transport_cut:{correlated}"), "exception": exception_detail.clone()}),
            );
        }
    }
    policy
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn route() -> Route {
        Route {
            id: "route-a".into(),
            name: "Probe".into(),
            stored_model: "openai/actual".into(),
            custom_provider: String::new(),
            upstream: "actual".into(),
            gate_model: "actual".into(),
            base: "http://127.0.0.1:9/v1".into(),
            managed_provider: None,
            key: String::new(),
            order: 0.,
            retry_order: Some(0.),
            context: None,
            info: json!({}),
            model_mode: None,
            wire: crate::wire::Wire::Chat,
            fixed: false,
            media: std::sync::atomic::AtomicU8::new(0),
            audio: false,
            slots: std::sync::Arc::new(crate::concurrency::Slots::new(Some(1))),
            state: Default::default(),
            search_rejected_at: Default::default(),
            native_gemini: false,
        }
    }

    fn route_with(id: &str, name: &str, base: &str) -> Route {
        let mut route = route();
        route.id = id.into();
        route.name = name.into();
        route.base = base.into();
        route.info = json!({"route_key": format!("route:{id}")});
        route
    }

    fn settings_with_failures(directory: &Path, failures: u32, seconds: f64) -> Runtime {
        std::fs::write(
            directory.join("runtime-settings.env"),
            format!(
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES={failures}\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS={seconds}\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_ORDINARY_ENABLED=1\n"
            ),
        )
        .unwrap();
        Runtime::open(directory).unwrap()
    }

    #[test]
    fn stream_failure_counts_route_errors_without_charging_request_refusals() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        for payload in [
            json!({"type":"invalid_request_error","message":"extra_body: extra inputs are not permitted"}),
            json!({"type":"invalid_request_error","message":"content policy violation"}),
            json!({"type":"invalid_request_error","message":"max_tokens is required"}),
            json!({"type":"upstream_error","message":"Upstream access forbidden, please contact administrator"}),
        ] {
            let error = super::super::streaming_recovery::stream_chunk_error(
                &json!({"type":"response.failed","response":{"status":"failed","error":payload}}),
            )
            .unwrap();
            assert!(
                stream_failure(&error, &settings).is_none(),
                "{}",
                error.reason
            );
        }
        for (payload, rate_limit) in [
            (
                json!({"type":"invalid_request_error","message":"Service temporarily unavailable"}),
                true,
            ),
            (
                json!({"code":"upstream_error","message":"Upstream request failed"}),
                false,
            ),
        ] {
            let error = super::super::streaming_recovery::stream_chunk_error(
                &json!({"type":"response.failed","response":{"status":"failed","error":payload}}),
            )
            .unwrap();
            let failure = stream_failure(&error, &settings).unwrap();
            assert_eq!(matches!(failure, Failure::RateLimit { .. }), rate_limit);
        }
    }

    #[test]
    fn cooldown_gate_reasons_follow_the_original_order() {
        for (settings_text, expected) in [
            (
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=0\nYOUNG_ROUTER_RECOVERY_POLICY_SERVER=error\n",
                "cooldown_disabled",
            ),
            (
                "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_ORDINARY_ENABLED=0\nYOUNG_ROUTER_RECOVERY_POLICY_SERVER=error\n",
                "recording_disabled_for_request_class",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("runtime-settings.env"), settings_text).unwrap();
            let settings = Runtime::open(directory.path()).unwrap();
            let activity = crate::activity::Activity::new(directory.path());
            let body = json!({"model": "Probe"});
            let trace = CooldownTrace {
                activity: &activity,
                body: &body,
                exception: None,
            };
            let policy = record(&settings, &route(), Failure::Server, false, 2, Some(&trace));
            assert_eq!(policy, Policy::Recovery, "{expected}");
            let log =
                std::fs::read_to_string(directory.path().join("server.log")).unwrap_or_default();
            assert!(log.contains(expected), "{expected}: {log}");
            assert!(!log.contains("policy:error"), "{expected}: {log}");
        }
    }

    #[test]
    fn hedge_loss_default_requires_two_losses_before_cooling_a_route() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("runtime-settings.env"),
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
        )
        .unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        let activity = crate::activity::Activity::new(directory.path());
        let body = json!({"model":"Probe"});
        let trace = CooldownTrace {
            activity: &activity,
            body: &body,
            exception: None,
        };
        assert_eq!(
            record(
                &settings,
                &route(),
                Failure::HedgeLoss,
                false,
                2,
                Some(&trace)
            ),
            Policy::RecoveryCooldown
        );
        let path = state_path(&settings);
        let first = crate::runtime_store::read_document(&path).unwrap();
        assert_eq!(first["cooldowns"]["id:route-a"]["cooldown_until"], 0.0);
        assert_eq!(
            record(
                &settings,
                &route(),
                Failure::HedgeLoss,
                false,
                2,
                Some(&trace)
            ),
            Policy::RecoveryCooldown
        );
        let second = crate::runtime_store::read_document(&path).unwrap();
        assert!(
            second["cooldowns"]["id:route-a"]["cooldown_until"]
                .as_f64()
                .is_some_and(|until| until > 0.0)
        );
    }

    #[test]
    fn route_cut_failure_publishes_correlation_traces() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        let activity = crate::activity::Activity::new(directory.path());
        let body = json!({"model": "Probe"});
        let trace = CooldownTrace {
            activity: &activity,
            body: &body,
            exception: None,
        };

        let mut first = route();
        first.id = "route-a".into();
        first.base = "http://host-a.test/v1".into();
        assert_eq!(
            record(&settings, &first, Failure::RouteCut, false, 2, Some(&trace)),
            Policy::RecoveryCooldown
        );

        let mut second = route();
        second.id = "route-b".into();
        second.base = "http://host-b.test/v1".into();
        assert_eq!(
            record(
                &settings,
                &second,
                Failure::RouteCut,
                false,
                2,
                Some(&trace)
            ),
            Policy::RecoveryCooldown
        );

        let log = std::fs::read_to_string(directory.path().join("server.log")).unwrap();
        assert!(log.contains("deployment_cooldown_started"));
        assert!(log.contains("deployment_cooldown_cleared"));
        assert!(log.contains("correlated_transport_cut:host-a.test"));
    }

    #[test]
    fn cooldown_trace_carries_the_supplied_exception_summary() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        let activity = crate::activity::Activity::new(directory.path());
        let body = json!({"model": "Probe"});
        let summary = json!({
            "class": "BadRequestError",
            "status_code": 503,
            "reason": "server",
            "text": "temporarily unavailable",
            "recovery_policy": "recovery_cooldown",
        });
        let trace = CooldownTrace {
            activity: &activity,
            body: &body,
            exception: Some(summary.clone()),
        };
        record(&settings, &route(), Failure::Server, false, 2, Some(&trace));
        record(&settings, &route(), Failure::Server, false, 2, Some(&trace));
        let log = std::fs::read_to_string(directory.path().join("server.log")).unwrap();
        assert!(log.contains("deployment_cooldown_started"), "{log}");
        assert!(log.contains("\"class\":\"BadRequestError\""), "{log}");
        assert!(log.contains("\"status_code\":503"), "{log}");

        let declined_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            declined_dir.path().join("runtime-settings.env"),
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=0\n",
        )
        .unwrap();
        let settings = Runtime::open(declined_dir.path()).unwrap();
        let activity = crate::activity::Activity::new(declined_dir.path());
        let trace = CooldownTrace {
            activity: &activity,
            body: &body,
            exception: Some(summary),
        };
        assert_eq!(
            record(&settings, &route(), Failure::Server, false, 2, Some(&trace)),
            Policy::Recovery
        );
        let log = std::fs::read_to_string(declined_dir.path().join("server.log")).unwrap();
        assert!(log.contains("deployment_cooldown_declined"), "{log}");
        assert!(log.contains("\"class\":\"BadRequestError\""), "{log}");
    }

    #[test]
    fn clear_falls_back_to_local_health_when_shared_state_cannot_be_updated() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        let route = route();
        {
            let mut health = route.state.lock().unwrap();
            health.failed = 2;
            health.until = Some(Instant::now() + Duration::from_secs(60));
            health.network_failure = true;
        }
        // The shared document opens under `.litellm-runtime`; a file there
        // makes the transaction fail the way a locked database does.
        std::fs::write(directory.path().join(".litellm-runtime"), "not a directory").unwrap();
        clear(&settings, std::slice::from_ref(&route), &route, None);
        let health = route.state.lock().unwrap();
        assert_eq!(health.failed, 0);
        assert!(health.until.is_none());
        assert!(!health.network_failure);
    }

    #[test]
    fn quota_reset_header_fallback_requires_a_window_and_respects_body_precedence() {
        let window =
            |status, text, retry_after| is_quota_window_rate_limit(status, text, 60.0, retry_after);
        assert!(!window(429, "quota resets soon", Some(60.0)));
        assert!(window(429, "quota resets soon", Some(60.001)));
        assert!(!window(429, "rate limit", Some(90.0)));
        assert!(!window(503, "quota resets soon", Some(90.0)));
        assert!(!window(
            429,
            "usage resets at 2020-01-01 00:00:00 utc+8",
            Some(90.0)
        ));
        assert!(window(
            429,
            "usage resets at 2099-01-01 00:00:00 utc-08:00",
            Some(0.0)
        ));
        assert!(window(429, "quota resets in 2 minutes", Some(0.0)));
        assert!(!window(
            429,
            "quota resets soon, retry-after: 2 minutes",
            Some(0.0)
        ));
        assert!(window(
            429,
            "quota resets soon, retry-after: 2 minutes",
            None
        ));
        assert_eq!(
            quota_reset_absolute_seconds("reset at 0000-01-01 00:00:00"),
            None
        );
    }

    #[test]
    fn retry_after_header_parses_numeric_and_duration_values_only() {
        let mut headers = axum::http::HeaderMap::new();
        assert_eq!(retry_after_header(&headers), None);
        for (raw, expected) in [
            ("0", Some(0.0)),
            ("1.25", Some(1.25)),
            ("Retry Again In 1.5 Minutes", Some(90.0)),
            ("-2", None),
            ("NaN", None),
            ("inf", None),
            ("abc", None),
        ] {
            headers.insert("Retry-After", raw.parse().unwrap());
            assert_eq!(retry_after_header(&headers), expected, "{raw}");
        }
    }

    #[test]
    fn recovery_diagnostic_reads_the_refusal_body_before_the_status_bucket() {
        let billing = recovery_diagnostic_with_text(429, false, "insufficient_quota", 60.0, None);
        assert_eq!(
            billing,
            json!({
                "kind": "billing",
                "title": "Billing or credit limit",
                "detail": "The upstream reported insufficient balance, quota, or credits.",
                "status_code": 429,
            })
        );
        let window = recovery_diagnostic_with_text(
            429,
            false,
            "Rate limit exceeded. quota resets in 30 minutes",
            60.0,
            None,
        );
        assert_eq!(window["kind"], "rate_limit_window");
        assert_eq!(window["title"], "Rate limit window closed");
        let capacity = recovery_diagnostic_with_text(
            503,
            false,
            "model concurrency limit reached: route-a is already serving 2 request(s) at once",
            60.0,
            None,
        );
        assert_eq!(capacity["kind"], "local_capacity");
        assert_eq!(capacity["title"], "This router's concurrency limit");
        assert!(capacity.get("status_code").is_none());
        let local_auth = recovery_diagnostic_with_text(
            400,
            false,
            r#"{"error":{"type":"no_db_connection"}}"#,
            60.0,
            None,
        );
        assert_eq!(local_auth["kind"], "local_gateway_auth");
        assert!(local_auth.get("status_code").is_none());
        let encrypted = recovery_diagnostic_with_text(
            400,
            false,
            "Encrypted function output content could not be decrypted or decoded",
            60.0,
            None,
        );
        assert_eq!(encrypted["kind"], "encrypted_replay_refused");
        let queued = recovery_diagnostic_with_text(
            403,
            false,
            "isQueued: true queueCount: 4 retryAfterSeconds: 30",
            60.0,
            None,
        );
        assert_eq!(queued["kind"], "upstream_queued");
        assert!(queued["detail"].as_str().unwrap().contains("a 30 s wait"));
        assert_eq!(format_g(0.000012345678), "1.23457e-05");
        assert_eq!(format_g(120000.0), "120000");
        assert_eq!(format_g(999999.9), "1e+06");
    }

    #[test]
    fn item_cap_failure_accumulates_item_cap_strikes_and_parks_on_the_second() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("runtime-settings.env"),
            "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES=2\nYOUNG_ROUTER_DEPLOYMENT_COOLDOWN_SECONDS=300\n",
        )
        .unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        let route = route();
        assert_eq!(
            record(&settings, &route, Failure::ItemCap, false, 2, None),
            Policy::RecoveryCooldown
        );
        let path = state_path(&settings);
        let document = crate::runtime_store::read_document(&path).unwrap();
        let state = &document["cooldowns"]["id:route-a"];
        assert_eq!(state["item_cap_cut"], true, "{document:?}");
        assert_eq!(state["item_cap_strikes"].as_array().unwrap().len(), 1);
        assert_eq!(state["failures"], 1);
        assert_eq!(state["cooldown_until"].as_f64(), Some(0.0));

        assert_eq!(
            record(&settings, &route, Failure::ItemCap, false, 2, None),
            Policy::RecoveryCooldown
        );
        let document = crate::runtime_store::read_document(&path).unwrap();
        let state = &document["cooldowns"]["id:route-a"];
        assert_eq!(state["item_cap_strikes"].as_array().unwrap().len(), 2);
        assert_eq!(state["failures"], 2);
        assert!(
            state["cooldown_until"]
                .as_f64()
                .is_some_and(|until| until > 0.0)
        );
    }

    #[test]
    fn confirmed_network_failure_cools_every_route_under_the_same_base_url() {
        let directory = tempfile::tempdir().unwrap();
        let settings = settings_with_failures(directory.path(), 2, 300.0);
        let routes = vec![
            route_with(
                "shared-a-one",
                "model-a",
                "https://api.shared-base.example/v1",
            ),
            route_with(
                "shared-a-two",
                "model-b",
                "https://api.shared-base.example/v1",
            ),
            route_with("other-one", "model-a", "https://api.other-base.example/v1"),
        ];
        let base_key = base_url_cooldown_key("https://api.shared-base.example/v1").unwrap();
        assert!(base_key.starts_with("base:"));

        record(&settings, &routes[0], Failure::Unreachable, false, 2, None);
        let path = state_path(&settings);
        let document = crate::runtime_store::read_document(&path).unwrap();
        assert_eq!(document["cooldowns"][&base_key]["failures"], 1);
        assert_eq!(document["cooldowns"]["id:shared-a-one"]["failures"], 1);
        assert_eq!(
            document["cooldowns"]["id:shared-a-one"]["cooldown_until"],
            0.0
        );
        sync_all(&settings, &routes);
        assert!(!route_is_cooling(&routes[0], Instant::now()));
        assert!(!route_is_cooling(&routes[1], Instant::now()));

        record(&settings, &routes[1], Failure::Unreachable, false, 2, None);
        sync_all(&settings, &routes);
        let now = Instant::now();
        assert!(route_is_cooling(&routes[0], now));
        assert!(route_is_cooling(&routes[1], now));
        assert!(!route_is_cooling(&routes[2], now));
        let cooled = vec![&routes[0], &routes[1]];
        let entries = cooldown_deployment_trace_entries(&cooled, now);
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            assert_eq!(entry["cooldown_key"].as_str(), Some(base_key.as_str()));
            assert_eq!(entry["network_failure"], true);
            assert_eq!(entry["cooldown_scope"], "base_url");
        }

        let document = crate::runtime_store::read_document(&path).unwrap();
        let state = &document["cooldowns"][&base_key];
        assert_eq!(state["failures"], 2);
        assert!(state["cooldown_until"].as_f64().unwrap() > epoch());
        assert_eq!(state["cooldown_scope"], "base_url");
        assert_eq!(state["network_failure"], true);
        assert_eq!(state["api_base_host"], "api.shared-base.example");
        for route_id in ["shared-a-one", "shared-a-two"] {
            let route_state = &document["cooldowns"][format!("id:{route_id}")];
            assert_eq!(route_state["failures"], 1);
            assert_eq!(route_state["cooldown_until"], 0.0);
            assert!(route_state.get("cooldown_scope").is_none());
        }

        clear(&settings, &routes, &routes[1], None);
        assert!(!route_is_cooling(&routes[0], Instant::now()));
        assert!(!route_is_cooling(&routes[1], Instant::now()));
        let document = crate::runtime_store::read_document(&path).unwrap();
        assert!(
            !document["cooldowns"]
                .as_object()
                .unwrap()
                .contains_key(&base_key)
        );
    }

    #[test]
    fn non_network_failures_still_cool_only_the_failing_deployment() {
        let directory = tempfile::tempdir().unwrap();
        let settings = settings_with_failures(directory.path(), 1, 300.0);
        let routes = vec![
            route_with(
                "plain-a-one",
                "model-a",
                "https://api.shared-base.example/v1",
            ),
            route_with(
                "plain-a-two",
                "model-b",
                "https://api.shared-base.example/v1",
            ),
        ];
        record(&settings, &routes[0], Failure::Server, false, 2, None);
        sync_all(&settings, &routes);
        assert!(route_is_cooling(&routes[0], Instant::now()));
        assert!(!route_is_cooling(&routes[1], Instant::now()));
        let health = routes[0].state.lock().unwrap();
        assert_eq!(health.cooldown_key.as_deref(), Some("id:plain-a-one"));
        assert!(health.cooldown_scope.is_none());
        drop(health);
        let document = crate::runtime_store::read_document(&state_path(&settings)).unwrap();
        assert_eq!(
            document["cooldowns"]["id:plain-a-one"]["network_failure"],
            false
        );
        assert!(
            document["cooldowns"]["id:plain-a-one"]
                .get("cooldown_scope")
                .is_none()
        );
    }

    #[test]
    fn success_under_the_base_url_resets_network_failure_streak() {
        let directory = tempfile::tempdir().unwrap();
        let settings = settings_with_failures(directory.path(), 2, 300.0);
        let routes = vec![
            route_with(
                "reset-a-one",
                "model-a",
                "https://api.shared-base.example/v1",
            ),
            route_with(
                "reset-a-two",
                "model-b",
                "https://api.shared-base.example/v1",
            ),
        ];
        let base_key = base_url_cooldown_key("https://api.shared-base.example/v1").unwrap();
        record(&settings, &routes[0], Failure::Unreachable, false, 2, None);
        let path = state_path(&settings);
        let document = crate::runtime_store::read_document(&path).unwrap();
        assert_eq!(document["cooldowns"][&base_key]["failures"], 1);
        assert_eq!(document["cooldowns"]["id:reset-a-one"]["failures"], 1);

        clear(&settings, &routes, &routes[1], None);
        let document = crate::runtime_store::read_document(&path).unwrap();
        assert!(
            !document["cooldowns"]
                .as_object()
                .unwrap()
                .contains_key(&base_key)
        );
        assert_eq!(document["cooldowns"]["id:reset-a-one"]["failures"], 1);

        record(&settings, &routes[0], Failure::Unreachable, false, 2, None);
        let document = crate::runtime_store::read_document(&path).unwrap();
        assert_eq!(document["cooldowns"][&base_key]["failures"], 1);
        assert_eq!(document["cooldowns"]["id:reset-a-one"]["failures"], 2);
        sync_all(&settings, &routes);
        let now = Instant::now();
        assert!(route_is_cooling(&routes[0], now));
        assert!(!route_is_cooling(&routes[1], Instant::now()));
        let entries = cooldown_deployment_trace_entries(&[&routes[0]], now);
        assert_eq!(entries[0]["cooldown_key"], "id:reset-a-one");
        assert_eq!(entries[0]["network_failure"], true);
        assert!(entries[0].get("cooldown_scope").is_none());
    }

    #[test]
    fn surface_rewritten_base_url_cools_only_its_own_base_path() {
        let directory = tempfile::tempdir().unwrap();
        let settings = settings_with_failures(directory.path(), 1, 300.0);
        let routes = vec![
            route_with(
                "surface-a-one",
                "model-a",
                "https://api.shared-base.example/v1",
            ),
            route_with(
                "surface-a-two",
                "model-b",
                "https://api.shared-base.example/v1",
            ),
            route_with(
                "surface-gateway",
                "model-c",
                "https://api.shared-base.example/gateway/v1",
            ),
        ];
        let request = route_with(
            "surface-a-one",
            "model-a",
            "https://api.shared-base.example/v1/messages",
        );
        record(&settings, &request, Failure::Unreachable, false, 2, None);
        sync_all(&settings, &routes);
        let now = Instant::now();
        assert!(route_is_cooling(&routes[0], now));
        assert!(route_is_cooling(&routes[1], now));
        assert!(!route_is_cooling(&routes[2], now));
    }

    #[test]
    fn cooling_only_selector_reads_base_url_cooldown_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let settings = settings_with_failures(directory.path(), 1, 300.0);
        let routes = vec![
            route_with(
                "select-a-one",
                "model-a",
                "https://api.shared-base.example/v1",
            ),
            route_with(
                "select-a-two",
                "model-a",
                "https://api.shared-base.example/v1",
            ),
        ];
        record(&settings, &routes[0], Failure::Unreachable, false, 2, None);
        sync_all(&settings, &routes);
        let now = Instant::now();
        let cooled = vec![&routes[0], &routes[1]];
        assert!(route_is_cooling(&routes[0], now));
        assert!(route_is_cooling(&routes[1], now));
        let earliest = cooled
            .iter()
            .filter_map(|route| route_cooldown_until(route, now))
            .min()
            .expect("shared cooldown expiry");
        assert!(earliest > now);
        let entries = cooldown_deployment_trace_entries(&cooled, now);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| {
            entry["cooldown_until"]
                .as_f64()
                .is_some_and(|until| until.is_finite() && until > epoch())
        }));
    }
}
