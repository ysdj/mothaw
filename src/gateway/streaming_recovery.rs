//! Route-recovery wire helpers from the original `proxy/streaming_recovery.py`.
//!
//! The original route-recovery poll keeps the client stream alive with
//! `response.metadata` events on the Responses wire and SSE comments on the
//! other wire forms.  Those frames carry the poll attempt number, not the
//! generic stream-keepalive sequence: the attempt, interval (`interval`) and
//! cooldown phases are separate from the ordinary delivery heartbeat.

use crate::wire::Wire;
use axum::body::Bytes;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

/// `_ROUTE_RECOVERY_SSE_KEEPALIVE_SECONDS` in the original.
pub(super) const ROUTE_RECOVERY_SSE_KEEPALIVE_SECONDS: f64 = 15.0;
/// `_ROUTE_RECOVERY_SSE_KEEPALIVE_MIN_DELAY_SECONDS` in the original.
pub(super) const ROUTE_RECOVERY_SSE_KEEPALIVE_MIN_DELAY_SECONDS: f64 = 1.0;
const KEEPALIVE_SECONDS_ENV: &str = "YOUNG_ROUTER_ROUTE_RECOVERY_SSE_KEEPALIVE_SECONDS";

pub(super) fn keepalive_seconds() -> f64 {
    std::env::var(KEEPALIVE_SECONDS_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(ROUTE_RECOVERY_SSE_KEEPALIVE_SECONDS)
}

/// `_route_recovery_sse_keepalive(attempt, request_data=..., phase=...)`.
pub(super) fn keepalive(wire: Wire, attempt: u64, phase: &str) -> Bytes {
    if wire == Wire::Responses {
        let event = json!({
            "type": "response.metadata",
            "metadata": {"phase": phase, "attempt": attempt},
        });
        return format!("event: response.metadata\ndata: {event}\n\n").into();
    }
    format!(": young_router route_recovery phase={phase} attempt={attempt}\n\n").into()
}

/// `_is_route_recovery_sse_keepalive` for delivered SSE chunks.
#[allow(dead_code)]
pub(super) fn is_keepalive(chunk: &[u8]) -> bool {
    if chunk.starts_with(b": young_router route_recovery ") {
        return true;
    }
    let Ok(text) = std::str::from_utf8(chunk) else {
        return false;
    };
    text.lines().any(|line| {
        line.strip_prefix("data:")
            .and_then(|data| serde_json::from_str::<Value>(data.trim()).ok())
            .is_some_and(|value| {
                value["type"] == "response.metadata"
                    && value["metadata"]
                        .get("phase")
                        .and_then(Value::as_str)
                        .is_some()
            })
    })
}

/// The status/text reading of `_is_upstream_model_not_found_error`.
pub(super) fn upstream_model_not_found(status: u16, text: &str) -> bool {
    if status != 404 || text.is_empty() {
        return false;
    }
    if text.contains("model_not_found") {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(index) = lower[offset..].find("model") {
        let after = offset + index + "model".len();
        let tail = &lower[after..after + (lower.len() - after).min(200)];
        if [
            "not found",
            "does not exist",
            "not supported",
            "unsupported",
            "unknown",
        ]
        .iter()
        .any(|marker| tail.contains(marker))
        {
            return true;
        }
        offset = after;
    }
    false
}

/// The HTTP-response subset of `_route_recovery_poll_keep_going`: whether a
/// single failed poll attempt still leaves a later attempt able to change the
/// outcome.  A validator refusal (400/422, size rejection, a thinking-replay
/// contract refusal, an unknown model) replays the same bytes against the
/// same route, so it ends the poll instead of holding the client open for the
/// rest of the recovery window.
fn route_recovery_poll_keep_going_with(
    status: u16,
    bytes: &[u8],
    recovery_policy: impl FnOnce(u16, &[u8]) -> &'static str,
) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if upstream_model_not_found(status, &text) {
        return false;
    }
    if super::trace_details::request_body_size_rejection(status, &text) {
        return false;
    }
    if matches!(status, 400 | 422) {
        // "No deployments available" is also a 400, but it is the poll's own
        // signal to refresh the order pool, not a validator refusing bytes.
        return super::streaming_error_fallback::no_deployments_available_error(&text);
    }
    if super::reasoning_replay::is_contract_error(status, bytes) {
        return false;
    }
    recovery_policy(status, bytes) != "error"
}

#[cfg(test)]
pub(super) fn route_recovery_poll_keep_going(status: u16, bytes: &[u8]) -> bool {
    route_recovery_poll_keep_going_with(status, bytes, super::trace_details::recovery_policy)
}

pub(super) fn route_recovery_poll_keep_going_for(
    status: u16,
    bytes: &[u8],
    settings: &crate::runtime::Runtime,
) -> bool {
    route_recovery_poll_keep_going_with(status, bytes, |status, bytes| {
        super::trace_details::recovery_policy_for(status, bytes, settings)
    })
}

/// `_CHANNEL_REFUSED_SINGLE_ROUTE_ROUNDS`: how many recovery rounds a
/// single-route group may spend on a station-channel refusal.  The station
/// picks its upstream channel per attempt, so a fresh attempt can be served
/// where the last one was refused; the bound keeps a station whose channels
/// all refuse from holding the client open for the whole recovery window.
pub(super) const CHANNEL_REFUSED_SINGLE_ROUTE_ROUNDS: u64 = 3;

/// The HTTP-response reading of `_is_upstream_channel_refused_error`.
pub(super) fn upstream_channel_refused(status: u16, bytes: &[u8]) -> bool {
    super::trace_details::trace_reason(status, bytes) == "upstream-channel-refused"
}

/// `_is_refusal_about_the_request_body`: a 4xx answer that took the request
/// and refused these bytes, not the route's availability.  A concurrency cap,
/// a pool answer and a model-unavailable answer are availability, not a
/// verdict on the body.
pub(super) fn refusal_about_the_request_body(status: u16, bytes: &[u8]) -> bool {
    let reason = super::trace_details::trace_reason(status, bytes);
    if matches!(
        reason.as_str(),
        "model-concurrency-limit" | "no-available-deployment" | "upstream-model-unavailable"
    ) {
        return false;
    }
    (400..500).contains(&status)
}

/// The `_sanitized_upstream_route_failure_message` sentence for the station's
/// channel refusal on a single-route group.  The station selects its channel
/// per attempt, so the sentence says a resend can reach another one without
/// promising a sibling route this group does not configure.
pub(super) fn channel_refused_single_route_message(model_group: &str) -> String {
    format!(
        "The station behind this route refused the attempt with its own upstream error for {model_group}. This group configures no other route, so the next attempt reaches the same station. The station selects its upstream channel per attempt, so another attempt can be served by a different one; send the message again. This attempt's stream ended without a terminal response event."
    )
}

/// The `_upstream_request_field_rejected_message` sentence for a refusal the
/// route answered about the field layout this proxy sent.
pub(super) fn request_field_rejected_message(model_group: &str) -> String {
    format!(
        "The upstream rejected this request's field layout for {model_group}, and no other candidate route accepted it. This is a payload-compatibility defect in the request this router sent, not something about the conversation; the route trace records the field the upstream named."
    )
}

/// `_synthesized_failed_response_event` wire pair and sentence for a refusal
/// about the body that ended a single-route recovery poll.  The body verdict
/// is what the client must read: the placeholder route-recovery code named
/// no cause at all.
pub(super) fn refusal_about_the_body_terminal(
    model_group: &str,
    status: u16,
    bytes: &[u8],
) -> (&'static str, &'static str, String) {
    if super::reasoning_replay::is_contract_error(status, bytes) {
        return (
            "invalid_request_error",
            "invalid_prompt",
            super::reasoning_replay::upstream_thinking_replay_rejected_message(model_group),
        );
    }
    match super::trace_details::trace_reason(status, bytes).as_str() {
        "upstream-request-field-rejected" => (
            "invalid_request_error",
            "invalid_prompt",
            request_field_rejected_message(model_group),
        ),
        _ => (
            "invalid_request_error",
            "invalid_prompt",
            format!(
                "{model_group} refused this request on every candidate route, and the route trace for this request names the refusal. No resend changes that answer; change the route or the request before sending it again."
            ),
        ),
    }
}

/// `_route_recovery_poll_router_cooldown_seconds`: parse the delay from the
/// pool's own sentence (``try again in 45 seconds``).  Zero means the answer
/// stated no park.
pub(super) fn router_cooldown_seconds(text: &str) -> f64 {
    let lower = text.to_ascii_lowercase();
    let marker = "try again in";
    let mut offset = 0;
    while let Some(index) = lower[offset..].find(marker) {
        let after = offset + index + marker.len();
        let rest = lower[after..].trim_start();
        let digits = rest
            .char_indices()
            .take_while(|(_, character)| character.is_ascii_digit() || *character == '.')
            .last()
            .map(|(index, _)| index + 1)
            .unwrap_or(0);
        if digits > 0 {
            let number = &rest[..digits];
            if rest[digits..].trim_start().starts_with("second")
                && let Ok(value) = number.parse::<f64>()
                && value.is_finite()
            {
                return value.max(0.0);
            }
        }
        offset = after;
    }
    0.0
}

/// `_configured_deployment_orders`: the distinct retry orders configured for
/// the selected model group, in ascending order.
pub(super) fn configured_retry_orders(orders: impl IntoIterator<Item = Option<f64>>) -> Vec<f64> {
    let mut collected: Vec<f64> = orders
        .into_iter()
        .flatten()
        .filter(|order| order.is_finite())
        .collect();
    collected.sort_by(|a, b| a.total_cmp(b));
    collected.dedup_by(|a, b| *a == *b);
    collected
}

/// `_next_configured_order`: advance to the next configured retry order and
/// wrap to the first one after the last.
pub(super) fn next_configured_order(orders: &[f64], previous_order: Option<f64>) -> Option<f64> {
    let first = *orders.first()?;
    let Some(previous) = previous_order else {
        return Some(first);
    };
    orders
        .iter()
        .copied()
        .find(|order| *order > previous)
        .or(Some(first))
}

pub(super) const ROUTE_RECOVERY_FORCED_TARGET_ORDER_KEY: &str =
    "_route_recovery_forced_target_order";

pub(super) fn forced_target_order(request: &Value) -> Option<f64> {
    request
        .get(ROUTE_RECOVERY_FORCED_TARGET_ORDER_KEY)
        .and_then(crate::responses_request::coerce_order)
}

/// Port of `_route_recovery_exhausted_order`: the order the next poll round
/// advances from.  The exception's failed route is the strongest evidence,
/// followed by the request's current target and its deployment context.
pub(super) fn route_recovery_exhausted_order(
    request: &Value,
    failed_deployment_order: Option<f64>,
) -> Option<f64> {
    failed_deployment_order
        .or_else(|| crate::responses_request::request_target_order(Some(request)))
        .or_else(|| crate::responses_request::deployment_order_from_request(request))
}

fn write_excluded_deployment_ids(request: &mut Value, excluded: &BTreeSet<String>) {
    let serialized: Vec<String> = excluded.iter().cloned().collect();
    let Some(object) = request.as_object_mut() else {
        return;
    };
    if serialized.is_empty() {
        object.remove("_excluded_deployment_ids");
    } else {
        object.insert(
            "_excluded_deployment_ids".into(),
            Value::Array(serialized.iter().cloned().map(Value::String).collect()),
        );
    }
    let metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned();
    let Some(mut metadata) = metadata else {
        return;
    };
    if serialized.is_empty() {
        if metadata.remove("excluded_deployment_ids").is_some() {
            object.insert("litellm_metadata".into(), Value::Object(metadata));
        }
    } else {
        metadata.insert(
            "excluded_deployment_ids".into(),
            Value::Array(serialized.into_iter().map(Value::String).collect()),
        );
        object.insert("litellm_metadata".into(), Value::Object(metadata));
    }
}

/// `_reset_route_exhaustion_retry_state`: reset or preserve the request's
/// target-order and exclusion constraints before the next poll attempt.
pub(super) fn reset_route_exhaustion_retry_state(
    request: &mut Value,
    failed_deployment_id: Option<&str>,
    preserve_failed_deployment: bool,
    preserve_existing_exclusions: bool,
    preserve_target_order: bool,
) -> Option<f64> {
    reset_route_exhaustion_retry_state_with_failed_order(
        request,
        failed_deployment_id,
        None,
        preserve_failed_deployment,
        preserve_existing_exclusions,
        preserve_target_order,
    )
}

pub(super) fn reset_route_exhaustion_retry_state_with_failed_order(
    request: &mut Value,
    failed_deployment_id: Option<&str>,
    failed_deployment_order: Option<f64>,
    preserve_failed_deployment: bool,
    preserve_existing_exclusions: bool,
    preserve_target_order: bool,
) -> Option<f64> {
    let target_order =
        crate::responses_request::request_target_order(Some(request)).or(failed_deployment_order);
    let mut existing: BTreeSet<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(request))
            .into_iter()
            .collect();
    if preserve_failed_deployment
        && let Some(failed) = failed_deployment_id.filter(|value| !value.is_empty())
    {
        existing.insert(failed.to_owned());
        write_excluded_deployment_ids(request, &existing);
    } else if preserve_existing_exclusions && !existing.is_empty() {
        write_excluded_deployment_ids(request, &existing);
    } else {
        write_excluded_deployment_ids(request, &BTreeSet::new());
    }
    if let Some(object) = request.as_object_mut() {
        if preserve_target_order && let Some(order) = target_order {
            object.insert("_target_order".into(), json!(order));
        } else {
            object.remove("_target_order");
        }
    }
    target_order
}

/// `_sleep_route_recovery_poll_interval`: yield the route-recovery keepalive
/// frames while sleeping between recovery rounds.  A delay shorter than the
/// one-second minimum only emits when the caller asks for a short-delay frame
/// (the cooldown branch does, the attempt interval does not).
pub(super) fn sleep_route_recovery_poll_interval(
    delay_seconds: f64,
    attempt: u64,
    wire: Wire,
    phase: &'static str,
    emit_for_short_delay: bool,
) -> impl futures_util::Stream<Item = Bytes> {
    async_stream::stream! {
        if delay_seconds <= 0.0 {
            return;
        }
        if delay_seconds < ROUTE_RECOVERY_SSE_KEEPALIVE_MIN_DELAY_SECONDS {
            if emit_for_short_delay {
                yield keepalive(wire, attempt, phase);
            }
            tokio::time::sleep(Duration::from_secs_f64(delay_seconds)).await;
            return;
        }
        let mut remaining = delay_seconds;
        while remaining > 0.0 {
            yield keepalive(wire, attempt, phase);
            let sleep_seconds = keepalive_seconds().min(remaining);
            tokio::time::sleep(Duration::from_secs_f64(sleep_seconds)).await;
            remaining -= sleep_seconds;
        }
    }
}

/// The `_stream_chunk_error_exception` classification of one parsed SSE
/// payload.  A station's ``upstream_error`` envelope carries no HTTP status;
/// the original synthesizes 502 for it so the route is treated as a route
/// failure, and the wording classifier can still name a field-level refusal.
pub(super) struct StreamChunkError {
    pub status: Option<u16>,
    pub text: String,
    pub reason: String,
    #[cfg(test)]
    pub recovery_policy: &'static str,
}

fn router_terminal_failure(event: &Value) -> bool {
    event["type"] == "response.failed"
        && matches!(
            event["response"]["error"]["code"].as_str(),
            Some(
                "image_generation_tool_unavailable"
                    | "router_restarting"
                    | "upstream_account_restricted"
                    | "upstream_client_outdated"
                    | "upstream_model_unpriced"
                    | "insufficient_quota"
                    | "upstream_compaction_failure"
                    | "upstream_compaction_unsupported"
                    | "upstream_relay_capacity"
                    | "upstream_route_failure"
            )
        )
}

pub(super) enum OpeningSummary {
    Release,
    End,
    Failure(axum::http::StatusCode, Bytes),
}

/// The first summary delta of a large Codex replay can be followed immediately by
/// a failed stream. Leave all bytes in the start buffer until the attempt commits.
pub(super) async fn guard_opening_summary(
    app: &crate::Shared,
    request: &Value,
    upstream: &mut reqwest::Response,
    prefix: &mut Vec<u8>,
    mut start: usize,
) -> Result<OpeningSummary, reqwest::Error> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(500);
    let mut held = 1;
    let discarded = |count: usize| {
        app.activity.record(
            "route-trace",
            super::codex_contract::route_trace(
                request,
                "responses_opening_summary_discarded",
                json!({"buffered_chunks":count,"elapsed_ms":started.elapsed().as_millis()}),
            ),
        );
    };
    while held < 128 && tokio::time::Instant::now() < deadline {
        let Some((len, sep)) = super::sse_separator(&prefix[start..]) else {
            // The response owns its partially read body. On timeout the normal
            // delivery loop resumes polling that same response and byte prefix.
            match tokio::time::timeout_at(deadline, upstream.chunk()).await {
                Err(_) => break,
                Ok(Ok(Some(chunk))) => prefix.extend_from_slice(&chunk),
                Ok(Ok(None)) => return Ok(OpeningSummary::End),
                Ok(Err(error)) => {
                    discarded(held);
                    return Err(error);
                }
            }
            continue;
        };
        let frame = &prefix[start..start + len];
        start += len + sep;
        let Some(event) = super::replay::frame_json(frame) else {
            if super::raw_sse_is_done(frame) {
                return Ok(OpeningSummary::End);
            }
            continue;
        };
        let kind = event["type"].as_str().unwrap_or_default();
        if matches!(kind, "error" | "response.failed")
            && !router_terminal_failure(&event)
            && let Some(error) = stream_chunk_error(&event)
            && super::streaming_error_fallback::priority_deployment_failover_error(
                error.status.unwrap_or(0),
                error.text.as_bytes(),
                request,
            )
        {
            discarded(held);
            let status = error
                .status
                .and_then(|code| axum::http::StatusCode::from_u16(code).ok())
                .filter(|s| s.is_server_error() || s.is_client_error())
                .unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
            let payload = stream_chunk_error_payload(&event).unwrap();
            return Ok(OpeningSummary::Failure(
                status,
                json!({"error":payload}).to_string().into(),
            ));
        }
        if !super::web_search_native::web_search_is_public_reasoning_summary_stream_event(kind) {
            break;
        }
        held += 1;
    }
    Ok(OpeningSummary::Release)
}

pub(super) fn stream_chunk_error_payload(value: &Value) -> Option<&Value> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Some(error);
    }
    let kind = value["type"]
        .as_str()
        .or_else(|| value["event"].as_str())
        .or_else(|| value["object"].as_str())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if kind == "error" || kind.ends_with(".error") {
        return Some(value);
    }
    let response = value
        .get("response")
        .filter(|response| response.is_object())?;
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Some(error);
    }
    if let Some(details) = response
        .get("incomplete_details")
        .filter(|details| !details.is_null())
    {
        let status = response["status"].as_str().unwrap_or_default();
        if matches!(status, "incomplete" | "failed" | "cancelled")
            || matches!(
                kind.as_str(),
                "response.incomplete" | "response.failed" | "response.cancelled"
            )
        {
            return Some(details);
        }
    }
    None
}

/// `_stream_chunk_error_exception` for one SSE frame.  Returns ``None`` for an
/// ordinary frame; an ``error`` frame (or a failed response envelope) yields
/// the status the original synthesizes, the joined sentence and the reason the
/// wording classifier gives it.
pub(super) fn stream_chunk_error(value: &Value) -> Option<StreamChunkError> {
    let error = stream_chunk_error_payload(value)?;
    let message = if let Some(text) = error.as_str() {
        text.to_owned()
    } else {
        ["message", "detail", "error"]
            .iter()
            .find_map(|key| error.get(*key).and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| error.to_string())
    };
    let error_type = error.get("type").and_then(Value::as_str);
    let error_code = error.get("code").and_then(Value::as_str);
    let mut text = message;
    if let Some(value) = error_type.filter(|value| !value.is_empty()) {
        text.push_str(&format!(" type={value}"));
    }
    if let Some(value) = error_code.filter(|value| !value.is_empty()) {
        text.push_str(&format!(" code={value}"));
    }
    let raw_status = error
        .get("status_code")
        .or_else(|| error.get("status"))
        .and_then(|value| {
            value.as_u64().map(|value| value as u16).or_else(|| {
                value
                    .as_str()
                    .and_then(|text| text.trim().parse::<u16>().ok())
            })
        });
    let lowered = text.to_ascii_lowercase();
    let explicit_status = matches!(
        error_code,
        Some("upstream_compaction_failure" | "upstream_route_failure")
    )
    .then(|| explicit_upstream_http_status(&lowered))
    .flatten();
    let status = raw_status.or(explicit_status).or_else(|| {
        if lowered.contains("rate_limit")
            || lowered.contains("rate limit")
            || lowered.contains("concurrency")
        {
            Some(429)
        } else if error_type == Some("invalid_request_error")
            || error_code == Some("invalid_request_error")
            || error_code == Some("thinking_signature_invalid")
            || error_code == Some("invalid_audio_data")
            || lowered
                .contains("encrypted function output content could not be decrypted or decoded")
        {
            Some(400)
        } else if error_type == Some("rate_limit_error") {
            Some(429)
        } else if error_type == Some("overloaded_error") {
            Some(529)
        } else if matches!(error_type, Some("api_error" | "server_error"))
            || error_code == Some("server_error")
        {
            Some(500)
        } else if (error_type == Some("upstream_error") && error_code != Some("stream_read_error"))
            || error_code == Some("upstream_error")
        {
            Some(502)
        } else {
            None
        }
    });
    let reason = super::trace_classifier::trace_reason(status.unwrap_or(0), text.as_bytes());
    #[cfg(test)]
    let recovery_policy =
        super::trace_details::recovery_policy(status.unwrap_or(0), text.as_bytes());
    Some(StreamChunkError {
        status,
        text,
        reason,
        #[cfg(test)]
        recovery_policy,
    })
}

/// Parse the explicit ``HTTP 4xx/5xx`` status carried by synthesized route
/// failures.  The original does this before the generic `invalid_request_error`
/// inference so an upstream 404 is not downgraded to 400.
fn explicit_upstream_http_status(lowered: &str) -> Option<u16> {
    lowered.match_indices("http").find_map(|(index, _)| {
        let before = lowered[..index].chars().next_back();
        if before.is_some_and(|character| character.is_alphanumeric() || character == '_') {
            return None;
        }
        let rest = &lowered[index + 4..];
        let rest = rest.trim_start();
        if rest.len() == lowered.len() - index - 4 {
            return None;
        }
        let digits = rest.get(..3)?;
        if !matches!(digits.as_bytes(), [b'4' | b'5', b'0'..=b'9', b'0'..=b'9']) {
            return None;
        }
        let after = rest[3..].chars().next();
        if after.is_some_and(|character| character.is_alphanumeric() || character == '_') {
            return None;
        }
        digits.parse().ok()
    })
}

/// `_route_recovery_poll_keep_going` for a mid-stream error frame's exception.
#[cfg(test)]
pub(super) fn stream_chunk_error_keep_going(error: &StreamChunkError) -> bool {
    if error.recovery_policy == "error" {
        return false;
    }
    route_recovery_poll_keep_going(error.status.unwrap_or(502), error.text.as_bytes())
}

pub(super) fn stream_chunk_error_keep_going_for(
    error: &StreamChunkError,
    settings: &crate::runtime::Runtime,
) -> bool {
    route_recovery_poll_keep_going_for(error.status.unwrap_or(502), error.text.as_bytes(), settings)
}

/// `_is_context_size_error` for a mid-stream error frame's exception.  The
/// wording classifier is the same one the HTTP-response path uses; the
/// original checks it before any retry classification so a context refusal
/// leaves the poll instead of replaying the same bytes.
pub(super) fn stream_chunk_error_context_size(error: &StreamChunkError) -> bool {
    super::trace_details::context_size_error(&error.text.to_ascii_lowercase())
}

/// The `_trace_exception` fields a stream chunk error gives the poll's trace.
pub(super) fn stream_chunk_error_trace_exception(error: &StreamChunkError) -> Value {
    json!({
        "status_code": error.status,
        "reason": error.reason,
        "message": error.text,
    })
}

/// `_request_body_size_rejected`: whether an earlier route already refused
/// this request body by size.  The original records this request-scoped mark
/// in `litellm_metadata` (and accepts it at `metadata`/`litellm_params`).
pub(super) fn request_body_size_rejected(request: &Value) -> bool {
    fn marked(container: &Value) -> bool {
        ["litellm_metadata", "metadata"].iter().any(|key| {
            container
                .get(*key)
                .and_then(Value::as_object)
                .and_then(|metadata| metadata.get("request_body_size_rejected"))
                .and_then(Value::as_bool)
                == Some(true)
        })
    }
    marked(request)
        || request
            .get("litellm_params")
            .is_some_and(|params| params.is_object() && marked(params))
}

fn response_item_is_web_search_call(item: &Value) -> bool {
    item["type"].as_str() == Some("web_search_call")
}

fn completed_is_web_search_only(value: &Value) -> bool {
    if !super::responses_terminal::is_completed_event(value) {
        return false;
    }
    let Some(output) = value["response"]["output"].as_array() else {
        return false;
    };
    !output.is_empty() && output.iter().all(response_item_is_web_search_call)
}

/// Whether this Responses frame is thinking the client can already read.
fn public_reasoning_delta(value: &Value, request_data: &Value) -> bool {
    let kind = value["type"].as_str().unwrap_or_default();
    if kind == "response.reasoning_summary_text.delta" {
        return value["delta"]
            .as_str()
            .is_some_and(|delta| !delta.trim().is_empty());
    }
    if kind == "response.reasoning_text.delta" {
        return value["delta"]
            .as_str()
            .is_some_and(|delta| !delta.trim().is_empty())
            && super::replay::allows_public_reasoning(request_data);
    }
    false
}

/// The Responses reading of `_stream_chunk_has_visible_output`: a frame that
/// carries answer text or tool activity the client can read.
fn response_chunk_has_visible_output(value: &Value) -> bool {
    let kind = value["type"].as_str().unwrap_or_default();
    if kind.contains("reasoning") {
        return false;
    }
    if matches!(
        kind,
        "response.output_text.delta"
            | "response.refusal.delta"
            | "response.function_call_arguments.delta"
    ) {
        return value["delta"]
            .as_str()
            .is_some_and(|delta| !delta.trim().is_empty());
    }
    if matches!(
        kind,
        "response.output_item.added" | "response.output_item.done"
    ) {
        return super::replay::output_item_has_usable_output(&value["item"]);
    }
    if super::responses_terminal::is_completed_event(value) {
        return super::replay::completed_has_usable_output(value);
    }
    if kind.contains("tool_call") || kind.contains("function_call") {
        return true;
    }
    false
}

/// `_stream_chunk_has_deliverable_route_recovery_output`: whether a Responses
/// route-recovery attempt frame ends this poll's buffer window and commits the
/// attempt to the client.  A frame the client cannot read (a lifecycle event,
/// an empty completion, a web-search-only completion, a metadata comment) does
/// not.
pub(super) fn route_recovery_chunk_is_deliverable(frame: &[u8], request_data: &Value) -> bool {
    let Some(value) = super::replay::frame_json(frame) else {
        return false;
    };
    let kind = value["type"].as_str().unwrap_or_default().to_owned();
    if super::capability_state::structured_compaction(request_data) {
        return super::responses_terminal::is_completed_event(&value)
            && !completed_is_web_search_only(&value)
            && super::replay::completed_has_usable_output(&value);
    }
    if matches!(
        kind.as_str(),
        "response.output_item.added" | "response.output_item.done"
    ) {
        if response_item_is_web_search_call(&value["item"]) {
            return false;
        }
        return response_chunk_has_visible_output(&value);
    }
    if kind == "response.web_search_call.completed" {
        return false;
    }
    if completed_is_web_search_only(&value) {
        return false;
    }
    if public_reasoning_delta(&value, request_data) {
        return true;
    }
    if response_chunk_has_visible_output(&value) {
        return true;
    }
    if super::responses_terminal::is_completed_event(&value)
        && !completed_is_web_search_only(&value)
        && super::replay::completed_has_usable_output(&value)
    {
        return true;
    }
    super::responses_terminal::is_incomplete_terminal(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_keepalive_matches_the_original_attempt_event() {
        let frame = keepalive(Wire::Responses, 3, "attempt");
        let text = std::str::from_utf8(&frame).unwrap();
        assert!(text.starts_with("event: response.metadata\ndata: "));
        assert!(text.ends_with("\n\n"));
        let data = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        let value: Value = serde_json::from_str(data).unwrap();
        assert_eq!(
            value,
            json!({"type": "response.metadata", "metadata": {"phase": "attempt", "attempt": 3}})
        );
        assert_eq!(value["metadata"], json!({"phase": "attempt", "attempt": 3}));
        assert!(value["metadata"].get("sequence").is_none());
        assert!(is_keepalive(&frame));
    }

    #[test]
    fn chat_keepalive_uses_the_route_recovery_sse_comment() {
        assert_eq!(
            &keepalive(Wire::Chat, 1, "cooldown")[..],
            b": young_router route_recovery phase=cooldown attempt=1\n\n"
        );
        assert_eq!(
            &keepalive(Wire::Messages, 0, "network")[..],
            b": young_router route_recovery phase=network attempt=0\n\n"
        );
        assert!(is_keepalive(
            b": young_router route_recovery phase=interval attempt=2\n\n"
        ));
        assert!(!is_keepalive(b": young_router keepalive sequence=4\n\n"));
    }

    #[tokio::test]
    async fn short_delay_only_emits_when_the_caller_asks() {
        use futures_util::StreamExt;
        let mut quiet = Box::pin(sleep_route_recovery_poll_interval(
            0.01,
            1,
            Wire::Chat,
            "interval",
            false,
        ));
        assert!(quiet.next().await.is_none());
        let mut loud = Box::pin(sleep_route_recovery_poll_interval(
            0.01,
            1,
            Wire::Chat,
            "cooldown",
            true,
        ));
        assert_eq!(
            loud.next().await.unwrap(),
            Bytes::from_static(b": young_router route_recovery phase=cooldown attempt=1\n\n")
        );
        assert!(loud.next().await.is_none());
    }

    #[test]
    fn poll_keep_going_stops_on_refusals_of_the_bytes_and_keeps_transient_answers() {
        assert!(route_recovery_poll_keep_going(
            503,
            br#"{"error":{"message":"temporarily unavailable"}}"#
        ));
        assert!(route_recovery_poll_keep_going(429, b"{}"));
        assert!(route_recovery_poll_keep_going(402, b"{}"));
        assert!(route_recovery_poll_keep_going(
            400,
            b"No deployments available for selected model, Try again in 45 seconds."
        ));
        assert!(!route_recovery_poll_keep_going(
            400,
            b"This model's maximum context length is 128000 tokens."
        ));
        assert!(!route_recovery_poll_keep_going(
            422,
            b"Unprocessable Entity"
        ));
        assert!(!route_recovery_poll_keep_going(
            400,
            b"the `reasoning_text` in the thinking mode must be passed back to the api."
        ));
        assert!(!route_recovery_poll_keep_going(413, b"payload too large"));
        assert!(!route_recovery_poll_keep_going(
            404,
            b"{\"error\":{\"code\":\"model_not_found\"}}"
        ));
        assert!(!route_recovery_poll_keep_going(
            404,
            b"the model does not exist"
        ));
    }

    #[test]
    fn router_cooldown_seconds_reads_the_pool_sentence() {
        assert_eq!(
            router_cooldown_seconds(
                "No deployments available for selected model, Try again in 45 seconds."
            ),
            45.0
        );
        assert_eq!(router_cooldown_seconds("try again in 1.5 seconds"), 1.5);
        assert_eq!(router_cooldown_seconds("no delay stated"), 0.0);
        assert_eq!(router_cooldown_seconds("try again in soon"), 0.0);
    }

    #[test]
    fn configured_orders_are_sorted_unique_and_advance_with_wrap() {
        let orders = configured_retry_orders([Some(3.0), None, Some(1.0), Some(2.0), Some(2.0)]);
        assert_eq!(orders, vec![1.0, 2.0, 3.0]);
        assert_eq!(next_configured_order(&orders, None), Some(1.0));
        assert_eq!(next_configured_order(&orders, Some(1.0)), Some(2.0));
        assert_eq!(next_configured_order(&orders, Some(2.0)), Some(3.0));
        assert_eq!(next_configured_order(&orders, Some(3.0)), Some(1.0));
        assert_eq!(next_configured_order(&[], Some(1.0)), None);
    }

    #[test]
    fn exhausted_order_prefers_failed_route_then_request_target_then_context() {
        let request = json!({
            "_target_order": 2,
            "model_info": {"id": "route", "order": 3}
        });
        assert_eq!(
            route_recovery_exhausted_order(&request, Some(3.0)),
            Some(3.0)
        );
        assert_eq!(route_recovery_exhausted_order(&request, None), Some(2.0));
        let context_only = json!({"model_info": {"id": "route", "order": 3}});
        assert_eq!(
            route_recovery_exhausted_order(&context_only, None),
            Some(3.0)
        );
        assert_eq!(route_recovery_exhausted_order(&json!({}), None), None);
    }

    #[test]
    fn forced_target_order_is_read_and_reset_with_failed_order_fallback() {
        let request = json!({ROUTE_RECOVERY_FORCED_TARGET_ORDER_KEY: "2"});
        assert_eq!(forced_target_order(&request), Some(2.0));
        let mut reset = json!({"_excluded_deployment_ids": ["a"]});
        assert_eq!(
            reset_route_exhaustion_retry_state_with_failed_order(
                &mut reset,
                Some("b"),
                Some(3.0),
                false,
                false,
                true,
            ),
            Some(3.0)
        );
        assert_eq!(reset["_target_order"], json!(3.0));
        assert!(reset.get("_excluded_deployment_ids").is_none());
    }

    #[test]
    fn retry_state_reset_preserves_or_clears_request_constraints_like_original() {
        let base = json!({
            "_excluded_deployment_ids": ["a"],
            "_target_order": "2",
            "litellm_metadata": {"excluded_deployment_ids": ["a"], "request_id": "r"}
        });

        let mut preserved = base.clone();
        assert_eq!(
            reset_route_exhaustion_retry_state(&mut preserved, Some("b"), true, false, true,),
            Some(2.0)
        );
        assert_eq!(preserved["_excluded_deployment_ids"], json!(["a", "b"]));
        assert_eq!(
            preserved["litellm_metadata"]["excluded_deployment_ids"],
            json!(["a", "b"])
        );
        assert_eq!(preserved["_target_order"], json!(2.0));

        let mut refreshed = base.clone();
        assert_eq!(
            reset_route_exhaustion_retry_state(&mut refreshed, Some("b"), false, false, false,),
            Some(2.0)
        );
        assert!(refreshed.get("_excluded_deployment_ids").is_none());
        assert!(
            refreshed["litellm_metadata"]
                .get("excluded_deployment_ids")
                .is_none()
        );
        assert_eq!(refreshed["litellm_metadata"]["request_id"], "r");
        assert!(refreshed.get("_target_order").is_none());

        let mut kept = base.clone();
        reset_route_exhaustion_retry_state(&mut kept, None, false, true, true);
        assert_eq!(kept["_excluded_deployment_ids"], json!(["a"]));
        assert_eq!(kept["_target_order"], json!(2.0));

        let mut bare = json!({"model": "m"});
        reset_route_exhaustion_retry_state(&mut bare, None, false, false, false);
        assert_eq!(bare, json!({"model": "m"}));
    }

    #[test]
    fn channel_refused_and_body_refusal_are_read_from_the_opening_answer() {
        assert!(upstream_channel_refused(
            502,
            b"upstream access forbidden, please contact administrator"
        ));
        assert!(!upstream_channel_refused(502, b"temporarily unavailable"));
        assert!(refusal_about_the_request_body(
            400,
            br#"{"error":{"message":"extra_body: extra inputs are not permitted"}}"#
        ));
        assert!(!refusal_about_the_request_body(
            400,
            b"no deployments available for selected model"
        ));
        assert!(!refusal_about_the_request_body(
            503,
            b"upstream temporarily unavailable"
        ));
        assert!(!refusal_about_the_request_body(
            503,
            b"model concurrency limit reached: already serving 16 request(s)"
        ));
    }

    #[test]
    fn refusal_about_the_body_terminal_names_the_original_wire_pair() {
        let (kind, code, message) = refusal_about_the_body_terminal(
            "Demo",
            400,
            br#"{"error":{"message":"extra_body: extra inputs are not permitted"}}"#,
        );
        assert_eq!((kind, code), ("invalid_request_error", "invalid_prompt"));
        assert!(message.contains("field layout"), "{message}");
    }

    #[test]
    fn stream_chunk_error_classifies_the_station_channel_refusal() {
        let value: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"upstream_error","message":"Upstream access forbidden, please contact administrator"}}"#,
        )
        .unwrap();
        let error = stream_chunk_error(&value).unwrap();
        assert_eq!(error.status, Some(502));
        assert_eq!(error.reason, "upstream-channel-refused");
        assert_eq!(error.recovery_policy, "recovery");
        assert!(stream_chunk_error_keep_going(&error));
        assert!(
            stream_chunk_error(&json!({"type":"response.output_text.delta","delta":"hi"}))
                .is_none()
        );
    }

    #[test]
    fn stream_chunk_errors_infer_server_status_from_error_codes() {
        for (payload, status) in [
            (
                json!({"code":"upstream_error","message":"Upstream request failed"}),
                502,
            ),
            (
                json!({"type":"upstream_error","message":"Upstream request failed"}),
                502,
            ),
            (
                json!({"code":"server_error","message":"Internal server error"}),
                500,
            ),
            (
                json!({"type":"server_error","message":"Internal server error"}),
                500,
            ),
        ] {
            let event =
                json!({"type":"response.failed","response":{"status":"failed","error":payload}});
            let error = stream_chunk_error(&event).unwrap();
            assert_eq!(error.status, Some(status));
            assert_eq!(error.reason, format!("upstream-status-{status}"));
            assert_eq!(error.recovery_policy, "recovery_cooldown");
        }
        let explicit = json!({"type":"response.failed","response":{"status":"failed","error":{"status_code":400,"code":"upstream_error","message":"extra_body: extra inputs are not permitted"}}});
        let error = stream_chunk_error(&explicit).unwrap();
        assert_eq!(error.status, Some(400));
        assert_eq!(error.reason, "upstream-request-field-rejected");
        assert_eq!(error.recovery_policy, "recovery");
    }

    #[test]
    fn stream_chunk_error_context_size_matches_a_context_refusal_only() {
        let context = stream_chunk_error(&json!({
            "type":"error",
            "error":{"type":"invalid_request_error","message":"prompt is too long: 1400000 tokens > 1000000 maximum"}
        }))
        .unwrap();
        assert!(stream_chunk_error_context_size(&context));
        let rate = stream_chunk_error(&json!({
            "type":"error",
            "error":{"type":"rate_limit_error","message":"rate limit"}
        }))
        .unwrap();
        assert!(!stream_chunk_error_context_size(&rate));
        assert_eq!(
            stream_chunk_error_trace_exception(&rate)["reason"],
            rate.reason
        );
    }

    #[test]
    fn synthesized_route_failures_keep_the_explicit_http_status() {
        for (status, code) in [
            (500, "upstream_compaction_failure"),
            (400, "upstream_route_failure"),
            (404, "upstream_compaction_failure"),
        ] {
            let value = json!({
                "type":"response.failed",
                "response":{
                    "status":"failed",
                    "error":{
                        "code":code,
                        "message":format!("upstream reported HTTP {status}")
                    }
                }
            });
            assert_eq!(stream_chunk_error(&value).unwrap().status, Some(status));
        }
        let unrelated = json!({
            "type":"response.failed",
            "response":{
                "status":"failed",
                "error":{"code":"other_failure","message":"upstream reported HTTP 404"}
            }
        });
        assert!(stream_chunk_error(&unrelated).unwrap().status.is_none());
        assert_eq!(explicit_upstream_http_status("nothttp 500"), None);
        assert_eq!(explicit_upstream_http_status("http500"), None);
        assert_eq!(explicit_upstream_http_status("http 500x"), None);
    }

    #[test]
    fn request_body_size_rejected_reads_the_sticky_metadata_mark() {
        assert!(request_body_size_rejected(&json!({
            "model":"m","litellm_metadata":{"request_body_size_rejected":true}
        })));
        assert!(request_body_size_rejected(&json!({
            "model":"m","metadata":{"request_body_size_rejected":true}
        })));
        assert!(!request_body_size_rejected(&json!({
            "model":"m","litellm_metadata":{"request_body_size_rejected":false}
        })));
        assert!(!request_body_size_rejected(&json!({"model":"m"})));
    }

    #[test]
    fn route_recovery_deliverable_ignores_lifecycle_and_web_search_only_completions() {
        let body = json!({"model":"m","input":"hi"});
        assert!(!route_recovery_chunk_is_deliverable(
            b"data: {\"type\":\"response.created\"}\n\n",
            &body
        ));
        assert!(route_recovery_chunk_is_deliverable(
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            &body
        ));
        assert!(!route_recovery_chunk_is_deliverable(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"web_search_call\"}}\n\n", &body));
        assert!(route_recovery_chunk_is_deliverable(b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n", &body));
    }
}
