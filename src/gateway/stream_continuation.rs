//! Output-limit continuation for native Chat/Messages streams.
//!
//! Mirrors the request-shape and payload rules from the original
//! `proxy/stream_continuation.py` module.  The stream layer owns the actual
//! splice into the client body.

use crate::wire::Wire;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

// Drive recovery in the response stream itself so dropping the client cancels
// the pending upstream request and any cooldown sleep along with it.
pub(super) fn with_recovery_keepalives<F, Fut>(run: F) -> impl futures_util::Stream<Item = Vec<u8>>
where
    F: FnOnce(mpsc::Sender<Vec<u8>>) -> Fut,
    Fut: std::future::Future<Output = Vec<Vec<u8>>>,
{
    async_stream::stream! {
        let (tx, mut rx) = mpsc::channel(1);
        let work = run(tx);
        tokio::pin!(work);
        let frames = loop {
            tokio::select! {
                Some(frame) = rx.recv() => yield frame,
                frames = &mut work => break frames,
            }
        };
        while let Ok(frame) = rx.try_recv() {
            yield frame;
        }
        for frame in frames {
            yield frame;
        }
    }
}

struct RecoveryRegistration<'a> {
    app: &'a crate::Shared,
    key: Option<String>,
}

impl Drop for RecoveryRegistration<'_> {
    fn drop(&mut self) {
        super::recovery::clear_route_recovery(&self.app.settings, self.key.as_deref());
    }
}

pub(super) const CONTINUATION_INSTRUCTION: &str = "Your previous answer was cut off because it reached the output limit. Continue it from exactly where it stopped. Do not repeat any text that was already written, do not restate the question, and do not add a preamble. Resume in the middle of the sentence if that is where it stopped.";
const STREAM_CONTINUATION_ENV: &str = "YOUNG_ROUTER_STREAM_CONTINUATION_ENABLED";
const MAX_CONTINUATION_ROUNDS_ENV: &str = "YOUNG_ROUTER_STREAM_CONTINUATION_MAX_ROUNDS";
const ROUTE_CEILING_SHORTFALL_TOKENS: u64 = 256;
const ROUTE_RECOVERY_ROUTER_COOLDOWN_WAITS: u64 = 2;
const SINGLE_ROUTE_EMPTY_POOL_ROUNDS: u64 = 2;

const CONTINUATION_REQUEST_KEYS: &[&str] = &[
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "reasoning",
    "reasoning_effort",
    "user",
    "service_tier",
    "seed",
    "stop",
    "response_format",
    "modalities",
    "parallel_tool_calls",
    "prediction",
    "stream_timeout",
    "api_base",
    "api_key",
    "api_version",
    "custom_llm_provider",
    "extra_body",
    "extra_headers",
    "prompt_cache_key",
    "generationConfig",
];

pub(super) fn max_continuation_rounds(app: &crate::Shared) -> usize {
    app.settings.count(MAX_CONTINUATION_ROUNDS_ENV)
}

pub(super) fn text_has_visible_content(value: &str) -> bool {
    !value.replace('\u{200b}', "").trim().is_empty()
}

/// Return an output ceiling reason from one parsed stream payload.  Chat uses
/// `choices[].finish_reason`; Messages uses `delta.stop_reason` or top-level
/// `stop_reason`.
pub(super) fn native_stream_output_limit_reason(value: &Value) -> Option<String> {
    let mut candidates = Vec::new();
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                candidates.push(reason);
            }
        }
    }
    for path in ["/delta/stop_reason", "/stop_reason"] {
        if let Some(reason) = value.pointer(path).and_then(Value::as_str) {
            candidates.push(reason);
        }
    }
    candidates.into_iter().find_map(|reason| {
        super::responses_terminal::output_limit_reason_from_text(reason)
            .map(str::to_owned)
            .or_else(|| {
                super::responses_terminal::is_output_limit_reason(reason)
                    .then(|| reason.to_ascii_lowercase())
            })
    })
}

fn message_content_allowed(part: &Value, is_chat: bool, role: &str) -> bool {
    if part.get("type").and_then(Value::as_str) == Some("text") {
        return part.get("text").is_some_and(Value::is_string);
    }
    is_chat
        && role == "user"
        && part.get("type").and_then(Value::as_str) == Some("image_url")
        && part.get("image_url").is_some_and(Value::is_object)
}

pub(super) fn request_is_continuable_native_stream(request_data: &Value, wire: Wire) -> bool {
    if wire == Wire::Responses || request_data.get("stream").and_then(Value::as_bool) != Some(true)
    {
        return false;
    }
    let is_chat = wire == Wire::Chat;
    if request_data.get("functions").is_some_and(json_truthy) {
        return false;
    }
    if let Some(tools) = request_data.get("tools").filter(|value| json_truthy(value)) {
        if !is_chat {
            return false;
        }
        let Some(tools) = tools.as_array() else {
            return false;
        };
        if tools.iter().any(|tool| {
            tool.get("type").and_then(Value::as_str) != Some("function") || !tool.is_object()
        }) {
            return false;
        }
    }
    if is_chat {
        if request_data
            .get("tool_choice")
            .is_some_and(|value| !matches!(value.as_str(), Some("auto" | "none") | None))
        {
            return false;
        }
        if request_data
            .get("n")
            .and_then(Value::as_i64)
            .is_some_and(|n| n != 1)
        {
            return false;
        }
        if let Some(format) = request_data.get("response_format").filter(|v| !v.is_null())
            && format != &json!({"type":"text"})
        {
            return false;
        }
        if let Some(modalities) = request_data.get("modalities").filter(|v| !v.is_null())
            && modalities != &json!(["text"])
        {
            return false;
        }
    }
    let Some(messages) = request_data.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if messages.is_empty() {
        return false;
    }
    let mut user_message_count = 0usize;
    for message in messages {
        let Some(message) = message.as_object() else {
            return false;
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(role, "system" | "user" | "assistant") && !(is_chat && role == "developer") {
            return false;
        }
        if ["tool_calls", "function_call", "audio", "refusal"]
            .iter()
            .any(|key| message.contains_key(*key))
        {
            return false;
        }
        if role == "user" {
            user_message_count += 1;
        }
        match message.get("content") {
            Some(Value::String(_)) => {}
            Some(Value::Array(parts)) => {
                for part in parts {
                    if part.is_object() && message_content_allowed(part, is_chat, role) {
                        continue;
                    }
                    return false;
                }
            }
            _ => return false,
        }
    }
    user_message_count > 0 && messages.last().and_then(|m| m["role"].as_str()) == Some("user")
}

pub(super) fn answer_concluded_its_structure(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || !text.starts_with('<') {
        return false;
    }
    let Some(end) = text.find('>') else {
        return false;
    };
    let inner = &text[1..end];
    let tag = inner.split_whitespace().next().unwrap_or_default();
    let mut chars = tag.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() || !chars.all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let tag = tag.to_ascii_lowercase();
    if !matches!(
        tag.as_str(),
        "ul" | "ol" | "dl" | "table" | "pre" | "blockquote" | "details" | "figure"
    ) {
        return false;
    }
    text.to_ascii_lowercase().ends_with(&format!("</{tag}>"))
}

pub(super) fn stopped_at_routes_own_ceiling(
    request_data: &Value,
    output_tokens: Option<u64>,
) -> bool {
    let Some(budget) = super::responses_terminal::output_token_budget(request_data) else {
        return true;
    };
    output_tokens.is_some_and(|used| {
        used > 0 && used < budget.saturating_sub(ROUTE_CEILING_SHORTFALL_TOKENS)
    })
}

/// Some OpenAI-compatible relays map their own hard ``max_output_tokens``
/// stop to ``finish_reason: stop``; the trailing usage count is the only
/// signal left.  Mirror the narrow 8180-8192 window and still honor a
/// client budget that is smaller.
pub(super) fn native_stream_usage_is_implicit_output_limit(
    request_data: &Value,
    output_tokens: Option<u64>,
) -> bool {
    let Some(output_tokens) = output_tokens.filter(|tokens| (8180..=8192).contains(tokens)) else {
        return false;
    };
    stopped_at_routes_own_ceiling(request_data, Some(output_tokens))
}

fn continuation_is_decided_by_engine(
    app: &crate::Shared,
    request_data: &Value,
    wire: Wire,
    answered_output_tokens: Option<u64>,
    delivered_text: &str,
) -> bool {
    if !request_is_continuable_native_stream(request_data, wire) {
        return false;
    }
    if answer_concluded_its_structure(delivered_text) {
        return false;
    }
    if app.settings.get(STREAM_CONTINUATION_ENV).as_deref() == Some("1") {
        return true;
    }
    stopped_at_routes_own_ceiling(request_data, answered_output_tokens)
}

pub(super) fn continuation_decision_with_declined_trace(
    app: &crate::Shared,
    trace_context: &Value,
    request_data: &Value,
    wire: Wire,
    answered_output_tokens: Option<u64>,
    delivered_text: &str,
) -> bool {
    let decided = continuation_is_decided_by_engine(
        app,
        request_data,
        wire,
        answered_output_tokens,
        delivered_text,
    );
    if !decided && answer_concluded_its_structure(delivered_text) {
        record_continuation_trace(
            app,
            trace_context,
            "native_stream_continuation_declined",
            json!({
                "reason": "answer_concluded",
                "delivered_chars": delivered_text.chars().count(),
            }),
        );
    }
    decided
}

pub(super) fn continuation_messages(messages: &[Value], delivered_text: &str) -> Vec<Value> {
    let mut out = messages.to_vec();
    if text_has_visible_content(delivered_text) {
        out.push(json!({"role":"assistant","content":delivered_text}));
        out.push(json!({"role":"user","content":CONTINUATION_INSTRUCTION}));
    }
    out
}

pub(super) fn continuation_request_payload(
    request_data: &Value,
    delivered_text: &str,
    require_visible_text: bool,
    wire: Wire,
) -> Option<Value> {
    let messages = request_data.get("messages")?.as_array()?;
    if !require_visible_text && !text_has_visible_content(delivered_text) {
        return None;
    }
    let mut payload = Map::new();
    for key in CONTINUATION_REQUEST_KEYS {
        if let Some(value) = request_data.get(*key) {
            payload.insert((*key).to_owned(), value.clone());
        }
    }
    payload.insert(
        "model".into(),
        request_data.get("model").cloned().unwrap_or(Value::Null),
    );
    let mut continued_messages = continuation_messages(messages, delivered_text);
    if wire == Wire::Messages {
        let max_tokens = request_data
            .get("max_tokens")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)?;
        payload.insert("call_type".into(), json!("anthropic_messages"));
        payload.insert("max_tokens".into(), json!(max_tokens));
        continued_messages
            .retain(|message| message.get("role").and_then(Value::as_str) != Some("system"));
        for key in [
            "system",
            "stop_sequences",
            "thinking",
            "top_k",
            "container",
            "metadata",
        ] {
            if let Some(value) = request_data.get(key) {
                payload.insert(key.to_owned(), value.clone());
            }
        }
    } else if stream_options_include_usage(request_data) {
        payload.insert("stream_options".into(), json!({"include_usage": true}));
    }
    payload.insert("messages".into(), Value::Array(continued_messages));
    payload.insert("stream".into(), Value::Bool(true));
    Some(Value::Object(payload))
}

fn write_excluded_ids(payload: &mut Value, excluded: &std::collections::BTreeSet<String>) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    if excluded.is_empty() {
        object.remove(crate::responses_request::EXCLUDED_DEPLOYMENT_IDS_KEY);
        return;
    }
    let values: Vec<Value> = excluded.iter().cloned().map(Value::String).collect();
    object.insert(
        crate::responses_request::EXCLUDED_DEPLOYMENT_IDS_KEY.into(),
        Value::Array(values),
    );
}

/// Selected-deployment marker for the route that produced `active_route_id`.
/// `_apply_selected_deployment_marker_to_request` writes this marker's
/// model_info / litellm_params onto the payload and merges the exclusions that
/// were already recorded on either the marker or the payload.
fn selected_deployment_marker(
    app: &crate::Shared,
    active_route_id: &str,
    marker_excluded: &[String],
) -> Option<Value> {
    if active_route_id.is_empty() {
        return None;
    }
    let cfg = app.config.read().unwrap();
    let route = cfg
        .routes
        .iter()
        .find(|route| route.id == active_route_id)?;
    let mut model_info = route.info.as_object().cloned().unwrap_or_default();
    model_info.insert("id".into(), Value::String(route.id.clone()));
    model_info
        .entry("order".to_owned())
        .or_insert_with(|| json!(route.order));
    model_info
        .entry("model".to_owned())
        .or_insert_with(|| Value::String(route.stored_model.clone()));
    if model_info
        .get("model_group")
        .and_then(Value::as_str)
        .is_none_or(|value| value.trim().is_empty())
    {
        model_info.insert("model_group".into(), Value::String(route.name.clone()));
    }
    let mut litellm_params = json!({
        "model": route.stored_model,
        "api_base": route.base,
        "order": route.retry_order.unwrap_or(route.order),
    });
    if !route.custom_provider.is_empty() {
        litellm_params["custom_llm_provider"] = Value::String(route.custom_provider.clone());
    }
    let mut marker_excluded: std::collections::BTreeSet<String> =
        marker_excluded.iter().cloned().collect();
    marker_excluded.extend(crate::responses_request::request_excluded_deployment_ids(
        Some(&route.info),
    ));
    let mut marker = json!({
        "model_info": model_info,
        "litellm_params": litellm_params,
    });
    if !marker_excluded.is_empty() {
        write_excluded_ids(&mut marker, &marker_excluded);
    }
    let surface = match route.wire {
        Wire::Chat => Some("openai/chat"),
        Wire::Responses => Some("openai/responses"),
        Wire::Messages => Some("anthropic"),
        Wire::Images => None,
    };
    if let Some(surface) = surface {
        marker["_young_router_current_upstream_url_surface"] = json!(surface);
    }
    Some(marker)
}

/// Port of `_apply_selected_deployment_marker_to_request`: pin the payload's
/// model_info/litellm_params/metadata to the selected route and merge the
/// marker's and payload's `_excluded_deployment_ids`.  It intentionally leaves
/// `_young_router_verified_fallback_deployment_ids` alone.
fn apply_selected_deployment_marker_to_payload(payload: &mut Value, marker: &Value) -> bool {
    let Some(model_info) = marker.get("model_info").and_then(Value::as_object) else {
        return false;
    };
    if model_info.is_empty() {
        return false;
    }
    let mut excluded: std::collections::BTreeSet<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(payload))
            .into_iter()
            .collect();
    excluded.extend(
        crate::responses_request::request_excluded_deployment_ids(Some(marker))
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
    );
    write_excluded_ids(payload, &excluded);
    true
}

/// Mirror of `_apply_current_selected_deployment_to_request` for the HTTP
/// payload path: the marker's model_info/litellm_metadata live in router kwargs
/// on Python, whereas Rust's dispatcher consumes `_excluded_deployment_ids` from
/// the body.  Keep that bookkeeping here so it never reaches an upstream.
fn apply_current_selected_deployment_to_payload(
    payload: &mut Value,
    state: &mut ContinuationRouteState,
    app: &crate::Shared,
) {
    let Some(marker) =
        selected_deployment_marker(app, &state.active_route_id, &state.marker_excluded)
    else {
        return;
    };
    let mut excluded: std::collections::BTreeSet<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(payload))
            .into_iter()
            .collect();
    excluded.extend(state.excluded_route_ids.iter().cloned());
    excluded.extend(
        crate::responses_request::request_excluded_deployment_ids(Some(&marker))
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
    );
    state.excluded_route_ids = excluded.clone();
    apply_selected_deployment_marker_to_payload(payload, &marker);
    write_excluded_ids(payload, &excluded);
}

/// Port of `_another_candidate_route_is_configured`: an enumerable group whose
/// routes are all excluded must not be sent back into another resume hop.
fn configured_routes_leave_a_candidate(
    configured: &std::collections::BTreeSet<String>,
    excluded: &std::collections::BTreeSet<String>,
) -> bool {
    configured.is_empty() || !configured.is_subset(excluded)
}

fn another_candidate_route_is_configured(
    app: &crate::Shared,
    group: &str,
    excluded: &std::collections::BTreeSet<String>,
) -> bool {
    if group.is_empty() {
        return true;
    }
    let cfg = app.config.read().unwrap();
    let configured: std::collections::BTreeSet<String> = cfg
        .routes
        .iter()
        .filter(|route| route.name == group)
        .map(|route| route.id.clone())
        .collect();
    configured_routes_leave_a_candidate(&configured, excluded)
}

fn continuation_route_payload(
    mut payload: Value,
    route_id: &str,
    excluded: &std::collections::BTreeSet<String>,
) -> Value {
    if let Some(object) = payload.as_object_mut() {
        if !route_id.is_empty() {
            object.insert(
                crate::responses_request::VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY.into(),
                json!([route_id]),
            );
        }
    }
    write_excluded_ids(&mut payload, excluded);
    payload
}

const INCOMPLETE_STREAM_ERROR: &str = "The upstream model route ended the stream before it reported the response as finished, so the stream ended without a terminal response event. Send the message again or choose another model route.";
const NO_VISIBLE_TEXT_ERROR: &str = "The upstream model route ended this answer without adding any text. Send the message again or choose another model route.";

struct ContinuationRouteState {
    request_id: String,
    active_route_id: String,
    excluded_route_ids: std::collections::BTreeSet<String>,
    marker_excluded: Vec<String>,
    route_group: String,
    hops_used: usize,
    last_diagnostic_status: u16,
    last_diagnostic_text: String,
}

impl ContinuationRouteState {
    fn new(route_id: &str, request: &Value, app: &crate::Shared) -> Self {
        let cfg = app.config.read().unwrap();
        let active = cfg
            .routes
            .iter()
            .find(|route| route.id == route_id)
            .map(|route| route.id.as_str())
            .unwrap_or(route_id);
        let group = cfg
            .routes
            .iter()
            .find(|route| route.id == active)
            .map(|route| route.name.clone())
            .unwrap_or_default();
        Self {
            request_id: super::context_window::request_id(request).unwrap_or_default(),
            active_route_id: active.to_owned(),
            excluded_route_ids: std::collections::BTreeSet::new(),
            marker_excluded: Vec::new(),
            route_group: group,
            hops_used: 0,
            last_diagnostic_status: 0,
            last_diagnostic_text: String::new(),
        }
    }
}

fn record_continuation_trace(
    app: &crate::Shared,
    trace_context: &Value,
    event: &str,
    fields: Value,
) {
    app.activity.record(
        "route-trace",
        super::codex_contract::route_trace_from_context(trace_context, event, fields),
    );
}

#[derive(Clone)]
struct ContinuationFailure {
    reason: &'static str,
    text: String,
    status_code: u16,
    retry_after: Option<f64>,
    failed_deployment_id: Option<String>,
    failed_deployment_order: Option<f64>,
}

fn continuation_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

impl ContinuationFailure {
    fn http(status: u16, bytes: &[u8]) -> Self {
        let text = String::from_utf8_lossy(bytes);
        let reason = super::trace_details::trace_reason(status, bytes);
        let reason = match reason.as_str() {
            "server" => "server",
            "rate_limit" => "rate_limit",
            "balance" => "balance",
            "request_error" => "request_error",
            "network" => "network",
            "stream_start_timeout" => "stream_start_timeout",
            "hedge_loss" => "hedge_loss",
            "item_cap" => "item_cap",
            "empty_completion" => "empty_completion",
            "upstream-truncated-stream" => "upstream-truncated-stream",
            _ => "other",
        };
        Self {
            reason,
            text: text.into_owned(),
            status_code: status,
            retry_after: None,
            failed_deployment_id: None,
            failed_deployment_order: None,
        }
    }

    fn for_route(mut self, app: &crate::Shared, deployment_id: Option<&str>) -> Self {
        let Some(deployment_id) = deployment_id.filter(|value| !value.trim().is_empty()) else {
            return self;
        };
        let cfg = app.config.read().unwrap();
        let Some(route) = cfg.routes.iter().find(|route| route.id == deployment_id) else {
            return self;
        };
        self.failed_deployment_id = Some(route.id.clone());
        self.failed_deployment_order = route.retry_order;
        self
    }

    fn trace_exception(
        &self,
        app: &crate::Shared,
        wire: Wire,
        state: &ContinuationRouteState,
    ) -> Value {
        let route_id = self
            .failed_deployment_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(&state.active_route_id);
        let mut value = {
            let cfg = app.config.read().unwrap();
            if let Some(route) = cfg.routes.iter().find(|route| route.id == route_id) {
                super::trace_details::exception(route, wire, self.status_code, self.text.as_bytes())
            } else {
                super::reasoning_replay::trace_exception(self.status_code, self.text.as_bytes())
            }
        };
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "recovery_policy".into(),
                json!(super::trace_details::recovery_policy_with_retry_after(
                    self.status_code,
                    self.text.as_bytes(),
                    |key| app.settings.explicit_get(key),
                    self.retry_after,
                )),
            );
            if let Some(id) = self.failed_deployment_id.as_ref()
                && !id.is_empty()
            {
                object.insert("failed_deployment_id".into(), json!(id));
            }
            if let Some(order) = self.failed_deployment_order {
                object.insert("failed_deployment_order".into(), json!(order));
            }
        }
        value
    }

    fn is_network_recovery(&self) -> bool {
        super::trace_details::trace_reason(self.status_code, self.text.as_bytes())
            == "upstream-network-connectivity"
            || self
                .text
                .to_ascii_lowercase()
                .contains("upstream connection failed")
    }
}

fn exclude_continuation_poll_route(
    active_request: &mut Value,
    state: &mut ContinuationRouteState,
    failed_route: String,
) -> Vec<String> {
    let mut excluded: std::collections::BTreeSet<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(active_request))
            .into_iter()
            .collect();
    excluded.extend(state.excluded_route_ids.iter().cloned());
    excluded.insert(failed_route);
    state.excluded_route_ids = excluded.clone();
    write_excluded_ids(active_request, &excluded);
    let mut values: Vec<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(active_request))
            .into_iter()
            .collect();
    values.sort();
    values
}

/// Reset the ordered route constraints for one recovery attempt, matching
/// `_reset_route_exhaustion_retry_state`.  Exclusions are kept only for the
/// exception class that produced them: a temporarily unavailable pool answer
/// carries no evidence that a particular route failed.
fn reset_continuation_attempt_constraints(
    payload: &mut Value,
    failure: &ContinuationFailure,
    refresh_after_exhausted_poll: bool,
    channel_refused_single_route: bool,
) {
    let no_deployments_available = super::streaming_error_fallback::no_deployments_available_error(
        &failure.text.to_ascii_lowercase(),
    );
    // A completed pool-wide cooldown clears the failure's deployment. The
    // active stream still names its source, which is eligible again now.
    let failed_route_id = failure.failed_deployment_id.as_deref();
    let preserve_failed =
        failed_route_id.is_some() && !no_deployments_available && !channel_refused_single_route;
    super::streaming_recovery::reset_route_exhaustion_retry_state_with_failed_order(
        payload,
        failed_route_id,
        failure.failed_deployment_order,
        preserve_failed,
        no_deployments_available && !refresh_after_exhausted_poll,
        no_deployments_available && !refresh_after_exhausted_poll,
    );
}

/// Read the shared cooldown document without exposing recovery internals to
/// the continuation module.  The returned `cooldown_until` is the earliest
/// deadline among the deployments whose group is entirely parked.
fn continuation_cooldown_wait(
    app: &crate::Shared,
    group: &str,
    payload: &Value,
    ignore_constraints: bool,
) -> Option<(f64, Vec<Value>)> {
    if group.trim().is_empty() {
        return None;
    }
    let cfg = app.config.read().unwrap().clone();
    super::recovery::sync_all(&app.settings, &cfg.routes);
    let routes: Vec<&crate::config::Route> = {
        let cfg = &cfg;
        cfg.routes
            .iter()
            .filter(|route| route.name == group)
            .collect()
    };
    if routes.is_empty() {
        return None;
    }
    let constraints = if ignore_constraints {
        None
    } else {
        Some(crate::responses_request::RetryTargetConstraints::from_request(payload))
    };
    if let Some(constraints) = &constraints
        && !routes
            .iter()
            .any(|route| constraints.allows(Some(route.id.as_str()), route.retry_order))
    {
        return None;
    }
    let now = std::time::Instant::now();
    let wall = continuation_epoch();
    let mut cooled = Vec::new();
    let mut available = false;
    for route in routes {
        if let Some(constraints) = &constraints
            && !constraints.allows(Some(route.id.as_str()), route.retry_order)
        {
            continue;
        }
        match super::recovery::route_cooldown_until(route, now) {
            Some(until) => {
                let remaining = until.saturating_duration_since(now).as_secs_f64();
                cooled.push(serde_json::json!({
                    "id": route.id,
                    "cooldown_until": wall + remaining,
                }));
            }
            _ => available = true,
        }
    }
    if available || cooled.is_empty() {
        return None;
    }
    let until = cooled
        .iter()
        .filter_map(|entry| entry["cooldown_until"].as_f64())
        .min_by(|left, right| left.total_cmp(right))?;
    Some((until, cooled))
}

fn continuation_cooldown_wait_delay(
    cooldown_until: f64,
    interval: std::time::Duration,
    deadline: Option<tokio::time::Instant>,
) -> std::time::Duration {
    let remaining_cooldown = (cooldown_until - continuation_epoch()).max(0.0);
    let remaining_poll = deadline
        .map(|deadline| {
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_secs_f64()
        })
        .unwrap_or(f64::INFINITY);
    std::time::Duration::from_secs_f64(
        interval
            .as_secs_f64()
            .min(remaining_cooldown.max(0.001))
            .min(remaining_poll.max(0.001))
            .max(0.001),
    )
}

/// Whether this continuation poll opened on a network recovery failure.
/// The original `_stream_route_recovery_poll` gives that class no deadline:
/// an external network outage is not this request's failure, so the client
/// stream waits through the recovery window (and beyond) instead of being
/// handed a terminal at the exact moment connectivity may come back.
fn continuation_network_recovery(exception: &Value, settings: &crate::runtime::Runtime) -> bool {
    if exception["reason"].as_str() == Some("upstream-network-connectivity") {
        return true;
    }
    let status = exception["status_code"].as_u64().unwrap_or(0) as u16;
    let text = exception["text"]
        .as_str()
        .or_else(|| exception["status_text"].as_str())
        .unwrap_or_default();
    if super::trace_details::recovery_policy_for(status, text.as_bytes(), settings) == "error" {
        return false;
    }
    super::trace_details::trace_reason(status, text.as_bytes()) == "upstream-network-connectivity"
        || text
            .to_ascii_lowercase()
            .contains("upstream connection failed")
}

fn publish_continuation_recovery_state(
    app: &crate::Shared,
    request: &Value,
    target_order: Option<f64>,
    route_state: &ContinuationRouteState,
    status: &str,
    attempt: u64,
    started: tokio::time::Instant,
    max_poll_seconds: f64,
    poll_interval_seconds: f64,
    attempt_timeout_seconds: Option<f64>,
    failure: &ContinuationFailure,
    cooldown_remaining_seconds: Option<f64>,
    cooldown_deployments: Option<Vec<Value>>,
    wire: Wire,
) -> Option<String> {
    let request_id = super::context_window::request_id(request)
        .or_else(|| (!route_state.request_id.is_empty()).then(|| route_state.request_id.clone()));
    let session_value = super::context_window::trace_session_value(request);
    let session = session_value
        .get("id")
        .or_else(|| session_value.get("name"))
        .and_then(Value::as_str);
    let config = app.config.read().unwrap();
    let route = config
        .routes
        .iter()
        .find(|route| route.id == route_state.active_route_id);
    let key = super::recovery::route_recovery_key(
        request_id.as_deref(),
        session,
        &route_state.route_group,
    );
    let request_summary = route.map(|route| {
        super::trace_details::request_summary(request, route, wire, wire, &app.settings)
    });
    let diagnostic_network = failure.reason == "network" || failure.is_network_recovery();
    super::recovery::upsert_route_recovery_with_details(
        &app.settings,
        super::recovery::RouteRecoveryRecord {
            key: &key,
            status,
            request_id: request_id.as_deref(),
            session,
            model_group: &route_state.route_group,
            attempt,
            max_poll_seconds,
            poll_interval_seconds,
            attempt_timeout_seconds,
            target_order,
            elapsed_seconds: Some(started.elapsed().as_secs_f64()),
            remaining_poll_seconds: Some(max_poll_seconds - started.elapsed().as_secs_f64()),
            status_code: failure.status_code,
            network: failure.reason == "network" || failure.is_network_recovery(),
            route,
            cooldown_remaining_seconds,
            cooldown_deployments,
            request: request_summary,
        },
        super::recovery::recovery_diagnostic_with_text(
            route_state.last_diagnostic_status,
            diagnostic_network,
            &route_state.last_diagnostic_text,
            super::recovery::quota_reset_horizon_seconds(&app.settings),
            failure.retry_after,
        ),
        route.map(|route| {
            super::trace_details::exception_for(
                route,
                wire,
                route_state.last_diagnostic_status,
                route_state.last_diagnostic_text.as_bytes(),
                &app.settings,
                failure.retry_after,
            )
        }),
    )
}

#[allow(clippy::too_many_arguments)]
async fn continuation_route_recovery_poll(
    request: &Value,
    seen_text: &str,
    require_visible_text: bool,
    wire: Wire,
    state: &mut ContinuationRouteState,
    retry: &super::stream::StreamingRetry,
    app: &crate::Shared,
    trace_context: &Value,
    round_number: usize,
    model: &str,
    keepalives: &mpsc::Sender<Vec<u8>>,
    exception: Value,
    opening_retry_after: Option<f64>,
) -> Option<axum::response::Response> {
    // `request` is the routing payload that opened this poll, not the raw
    // client body.  Keep every dispatcher-added field (request id, selected
    // route marker and exclusions) when the poll starts its first attempt.
    let mut active_request = request.clone();
    let (max_seconds, interval) = super::poll::limits(&app.settings, request);
    if max_seconds.is_zero() {
        return None;
    }
    record_continuation_trace(
        app,
        trace_context,
        "native_stream_continuation_recovery_poll_start",
        json!({
            "round": round_number,
            "deployment_id": state.active_route_id,
            "model": model,
            "exception": exception,
        }),
    );
    record_continuation_trace(
        app,
        trace_context,
        "route_recovery_poll_start",
        json!({
            "max_poll_seconds": max_seconds.as_secs_f64(),
            "poll_interval_seconds": interval.as_secs_f64(),
            "exception": exception,
        }),
    );
    let network_recovery = continuation_network_recovery(&exception, &app.settings);
    if network_recovery {
        keepalives
            .send(super::streaming_recovery::keepalive(wire, 0, "network").to_vec())
            .await
            .ok()?;
    }
    let deadline = (!network_recovery).then(|| tokio::time::Instant::now() + max_seconds);
    let recovery_started = tokio::time::Instant::now();
    let mut waited_for_all_cooldown = false;
    let mut attempt = 0u64;
    let opening_status = exception["status_code"].as_u64().unwrap_or(500) as u16;
    let opening_text = exception["text"]
        .as_str()
        .or_else(|| exception["status_text"].as_str())
        .unwrap_or_default();
    let opening_reason =
        super::trace_details::trace_reason(opening_status, opening_text.as_bytes());
    let single_route_group = {
        let cfg = app.config.read().unwrap();
        cfg.routes
            .iter()
            .filter(|route| route.name == state.route_group)
            .count()
            == 1
    };
    let mut configured_deployment_ids: Vec<String> = {
        let cfg = app.config.read().unwrap();
        cfg.routes
            .iter()
            .filter(|route| route.name == state.route_group)
            .map(|route| route.id.clone())
            .collect()
    };
    configured_deployment_ids.sort();
    let opening_was_local_stream_timeout = matches!(
        exception["reason"].as_str(),
        Some("stream_idle_timeout" | "stream_start_timeout")
    );
    let opening_refusal_was_a_cap = opening_reason == "model-concurrency-limit"
        || exception["reason"].as_str() == Some("model-concurrency-limit");
    let channel_refused_single_route = single_route_group
        && (opening_reason == "upstream-channel-refused"
            || exception["reason"].as_str() == Some("upstream-channel-refused"));
    let refusal_about_the_body = single_route_group
        && super::streaming_recovery::refusal_about_the_request_body(
            opening_status,
            opening_text.as_bytes(),
        );
    let mut single_route_empty_pool_rounds = 0_u32;
    let mut router_cooldown_waits = 0_u32;
    let mut router_cooldown_delay_seconds = 0.0_f64;
    let mut last_failure = ContinuationFailure::http(opening_status, opening_text.as_bytes())
        .for_route(
            app,
            exception["failed_deployment_id"]
                .as_str()
                .or(Some(state.active_route_id.as_str())),
        );
    last_failure.retry_after = opening_retry_after;
    let mut opening_contract_unhandled =
        super::reasoning_replay::is_contract_error(opening_status, opening_text.as_bytes());
    state.last_diagnostic_status = opening_status;
    state.last_diagnostic_text = opening_text.to_owned();
    let mut ignore_local_constraints = active_request
        .as_object_mut()
        .and_then(|object| object.remove("_route_recovery_ignore_local_constraints"))
        .is_some_and(|value| json_truthy(&value));
    let mut timer_body = active_request.clone();
    let attempt_timeout_seconds =
        super::stream::Timers::new_cached(&app.settings, &mut timer_body, true)
            .start_limit()
            .map(|limit| limit.as_secs_f64());
    let mut registration = RecoveryRegistration {
        app,
        key: publish_continuation_recovery_state(
            app,
            &active_request,
            crate::responses_request::request_target_order(Some(&active_request)),
            state,
            "polling",
            0,
            recovery_started,
            max_seconds.as_secs_f64(),
            interval.as_secs_f64(),
            attempt_timeout_seconds,
            &last_failure,
            None,
            None,
            wire,
        ),
    };
    loop {
        let now = tokio::time::Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            record_continuation_trace(
                app,
                trace_context,
                "route_recovery_poll_max_duration_reached",
                json!({
                    "poll_attempts": attempt,
                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                    "max_poll_seconds": max_seconds.as_secs_f64(),
                    "exception": exception,
                }),
            );
            break;
        }
        let no_deployments_available =
            super::streaming_error_fallback::no_deployments_available_error(
                &last_failure.text.to_ascii_lowercase(),
            );
        // The single-route replay below releases its own exclusion after a
        // pool answer. Inspect that same route before charging an empty round.
        let reopen_single_route = single_route_group && no_deployments_available;
        if let Some((cooldown_until, deployments)) = continuation_cooldown_wait(
            app,
            &state.route_group,
            &active_request,
            ignore_local_constraints || reopen_single_route,
        ) {
            waited_for_all_cooldown = true;
            let remaining = (cooldown_until - continuation_epoch()).max(0.0);
            record_continuation_trace(
                app,
                trace_context,
                "route_recovery_poll_waiting_for_cooldown",
                json!({
                    "poll_attempt": attempt,
                    "cooldown_until": cooldown_until,
                    "cooldown_remaining_seconds": (remaining * 1000.0).round() / 1000.0,
                    "cooldown_deployments": deployments,
                    "exception": exception,
                }),
            );
            let delay = continuation_cooldown_wait_delay(cooldown_until, interval, deadline);
            if let Some(key) = publish_continuation_recovery_state(
                app,
                &active_request,
                crate::responses_request::request_target_order(Some(&active_request)),
                state,
                "waiting",
                attempt,
                recovery_started,
                max_seconds.as_secs_f64(),
                delay.as_secs_f64(),
                attempt_timeout_seconds,
                &last_failure,
                Some(remaining),
                Some(deployments.clone()),
                wire,
            ) {
                registration.key = Some(key);
            }
            let mut sleeps = Box::pin(
                super::streaming_recovery::sleep_route_recovery_poll_interval(
                    delay.as_secs_f64(),
                    attempt,
                    wire,
                    "cooldown",
                    true,
                ),
            );
            while let Some(chunk) = sleeps.next().await {
                keepalives.send(chunk.to_vec()).await.ok()?;
            }
            continue;
        }
        if waited_for_all_cooldown {
            write_excluded_ids(&mut active_request, &std::collections::BTreeSet::new());
            if let Some(object) = active_request.as_object_mut() {
                object.remove("_target_order");
                object.remove(super::streaming_recovery::ROUTE_RECOVERY_FORCED_TARGET_ORDER_KEY);
            }
            last_failure.failed_deployment_id = None;
            last_failure.failed_deployment_order = None;
            state.excluded_route_ids.clear();
            waited_for_all_cooldown = false;
            ignore_local_constraints = false;
        }
        let now = tokio::time::Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            record_continuation_trace(
                app,
                trace_context,
                "route_recovery_poll_max_duration_reached",
                json!({
                    "poll_attempts": attempt,
                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                    "max_poll_seconds": max_seconds.as_secs_f64(),
                    "exception": exception,
                }),
            );
            break;
        }
        attempt += 1;
        let refresh_after_exhausted_poll = no_deployments_available && attempt > 1;
        let previous_order = super::streaming_recovery::route_recovery_exhausted_order(
            &active_request,
            last_failure.failed_deployment_order,
        );
        let next_order = if refresh_after_exhausted_poll {
            let orders: Vec<f64> = {
                let cfg = app.config.read().unwrap();
                cfg.routes
                    .iter()
                    .filter(|route| route.name == state.route_group)
                    .map(|route| route.retry_order.unwrap_or(route.order))
                    .collect()
            };
            super::streaming_recovery::next_configured_order(&orders, previous_order)
        } else {
            None
        };
        if refresh_after_exhausted_poll {
            let excluded_before_reset: Vec<String> = {
                let mut values: Vec<String> =
                    crate::responses_request::request_excluded_deployment_ids(Some(
                        &active_request,
                    ))
                    .into_iter()
                    .collect();
                values.sort();
                values
            };
            record_continuation_trace(
                app,
                trace_context,
                "route_recovery_poll_route_pool_reset",
                json!({
                    "poll_attempt": attempt,
                    "next_target_order": next_order,
                    "excluded_deployment_ids": excluded_before_reset,
                    "exception": exception,
                }),
            );
        }
        reset_continuation_attempt_constraints(
            &mut active_request,
            &last_failure,
            refresh_after_exhausted_poll,
            channel_refused_single_route,
        );
        if let Some(order) = next_order
            && let Some(object) = active_request.as_object_mut()
        {
            object.insert(
                super::streaming_recovery::ROUTE_RECOVERY_FORCED_TARGET_ORDER_KEY.into(),
                json!(order),
            );
        }
        if reopen_single_route {
            // The pool answer carries this request's own exclusion of the only
            // route; reopening it is the attempt that can reach an upstream.
            write_excluded_ids(&mut active_request, &std::collections::BTreeSet::new());
            if let Some(object) = active_request.as_object_mut() {
                object.remove("_target_order");
            }
            last_failure.failed_deployment_id = None;
            last_failure.failed_deployment_order = None;
            state.excluded_route_ids.clear();
        }
        let effective_order = super::streaming_recovery::forced_target_order(&active_request)
            .or_else(|| crate::responses_request::request_target_order(Some(&active_request)));
        // The original clears the forced order after every attempt.  It is a
        // one-round hint from the exhausted-pool refresh, not a new request
        // constraint that should override the next route's own failed order.
        if let Some(object) = active_request.as_object_mut() {
            object.remove(super::streaming_recovery::ROUTE_RECOVERY_FORCED_TARGET_ORDER_KEY);
        }
        // Build the replay only after the attempt constraints are reset.  The
        // original fallback round reads the request at this point, so its
        // cleared/reordered exclusions are the ones sent upstream.  Building
        // first kept the previous attempt's exclusion set in the body.
        let Some(mut payload) =
            continuation_request_payload(&active_request, seen_text, require_visible_text, wire)
        else {
            break;
        };
        // This replay is the recovery poll's own attempt.  A contract refusal
        // belongs to the poll, which excludes that route and advances the
        // order; letting the dispatcher hop on the same 400 would consume the
        // refusal before the poll could record the exclusion.
        if let Some(object) = payload.as_object_mut() {
            let metadata = object
                .entry("litellm_metadata".to_owned())
                .or_insert_with(|| json!({}));
            if let Some(metadata) = metadata.as_object_mut() {
                metadata.insert("route_recovery_poll_attempt".into(), Value::Bool(true));
            }
        }
        let excluded_from_active_request =
            crate::responses_request::request_excluded_deployment_ids(Some(&active_request));
        if !excluded_from_active_request.is_empty() {
            let excluded_from_active_request: std::collections::BTreeSet<String> =
                excluded_from_active_request.into_iter().collect();
            write_excluded_ids(&mut payload, &excluded_from_active_request);
        }
        if let Some(order) = effective_order {
            payload["_target_order"] = json!(order);
        }
        if let Some(object) = payload.as_object_mut() {
            object.remove(super::streaming_recovery::ROUTE_RECOVERY_FORCED_TARGET_ORDER_KEY);
        }
        if let Some(key) = publish_continuation_recovery_state(
            app,
            &active_request,
            effective_order,
            state,
            "polling",
            attempt,
            recovery_started,
            max_seconds.as_secs_f64(),
            interval.as_secs_f64(),
            attempt_timeout_seconds,
            &last_failure,
            None,
            None,
            wire,
        ) {
            registration.key = Some(key);
        }
        record_continuation_trace(
            app,
            trace_context,
            "route_recovery_poll_attempt_start",
            json!({
                "poll_attempt": attempt,
                "target_order": effective_order,
                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                "remaining_poll_seconds": deadline.map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64()),
                "exception": exception,
            }),
        );
        let timers = super::stream::Timers::new_cached(&app.settings, &mut payload, true);
        let attempt_timeout = timers
            .start_limit()
            .map(|limit| {
                if attempt > 1 {
                    deadline.map_or(limit, |deadline| {
                        limit.min(deadline.saturating_duration_since(now))
                    })
                } else {
                    limit
                }
            })
            .filter(|limit| !limit.is_zero());
        let excluded_before_attempt: std::collections::BTreeSet<String> =
            crate::responses_request::request_excluded_deployment_ids(Some(&active_request))
                .into_iter()
                .collect();
        let dispatch = retry(&state.active_route_id, Some(payload));
        let pending = async move {
            if let Some(timeout) = attempt_timeout {
                tokio::time::timeout(timeout, dispatch).await
            } else {
                Ok(dispatch.await)
            }
        };
        tokio::pin!(pending);
        let heartbeat =
            std::time::Duration::from_secs_f64(super::streaming_recovery::keepalive_seconds());
        let attempt_result = loop {
            tokio::select! {
                result = &mut pending => break result,
                _ = tokio::time::sleep(heartbeat) => {
                    keepalives.send(super::streaming_recovery::keepalive(wire, attempt, "attempt").to_vec()).await.ok()?;
                }
            }
        };
        let (response, selected) = match attempt_result {
            Ok(result) => result,
            Err(_) => {
                // This deadline belongs to the first event of the poll attempt.
                // Replaying the same continuation against the same silent route
                // cannot recover, and the original stops this exact local
                // stream-start timeout instead of spending the whole poll window.
                break;
            }
        };
        let selected_for_attempt = selected.clone();
        if let Some(selected) = selected {
            state.active_route_id = selected;
        }
        let mut local_empty_contract_failure: Option<ContinuationFailure> = None;
        if response.status().is_success() {
            apply_current_selected_deployment_to_payload(&mut active_request, state, app);
            let (response_parts, response_body) = response.into_parts();
            let response_bytes = axum::body::to_bytes(response_body, 16 * 1024 * 1024)
                .await
                .unwrap_or_default();
            let mut rest: &[u8] = &response_bytes[..];
            let mut has_deliverable_frame = false;
            let mut chunk_error = None;
            while let Some((length, separator)) = super::sse_separator(rest) {
                let frame = &rest[..length];
                if let Some(value) = super::replay::frame_json(frame)
                    && !super::streaming_recovery::is_keepalive(frame)
                {
                    if let Some(error) = super::streaming_recovery::stream_chunk_error(&value) {
                        chunk_error = Some(error);
                        break;
                    }
                    has_deliverable_frame = true;
                    break;
                }
                rest = &rest[length + separator..];
            }
            if let Some(error) = chunk_error {
                let status = error.status.unwrap_or(502);
                state.last_diagnostic_status = status;
                state.last_diagnostic_text = error.text.clone();
                last_failure = ContinuationFailure::http(status, error.text.as_bytes())
                    .for_route(app, selected_for_attempt.as_deref());
                let trace_exception = last_failure.trace_exception(app, wire, state);
                if super::streaming_recovery::stream_chunk_error_context_size(&error) {
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_context_size_error",
                        json!({
                            "poll_attempt": attempt,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            "exception": trace_exception.clone(),
                        }),
                    );
                    break;
                }
                if super::reasoning_replay::is_encrypted_replay_refused(
                    status,
                    error.text.as_bytes(),
                ) && let Some(outcome) =
                    super::reasoning_replay::with_encrypted_replay_stripped(&active_request)
                {
                    let dropped_items = outcome.dropped_items;
                    let repaired_items = outcome.repaired_items;
                    active_request = outcome.body;
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_encrypted_replay_stripped",
                        json!({
                            "poll_attempt": attempt,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            "dropped_items": dropped_items,
                            "repaired_items": repaired_items,
                            "exception": trace_exception.clone(),
                        }),
                    );
                }
                if super::reasoning_replay::is_contract_error(status, error.text.as_bytes()) {
                    let failed_route = last_failure
                        .failed_deployment_id
                        .clone()
                        .or_else(|| selected_for_attempt.clone())
                        .unwrap_or_else(|| state.active_route_id.clone());
                    let excluded =
                        exclude_continuation_poll_route(&mut active_request, state, failed_route);
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_route_excluded",
                        json!({
                            "poll_attempt": attempt,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            "excluded_deployment_ids": excluded,
                            "exception": trace_exception.clone(),
                        }),
                    );
                } else if !super::streaming_recovery::stream_chunk_error_keep_going_for(
                    &error,
                    &app.settings,
                ) {
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_terminal_error",
                        json!({
                            "poll_attempt": attempt,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            "exception": trace_exception.clone(),
                        }),
                    );
                    break;
                } else {
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_attempt_failed",
                        json!({
                            "poll_attempt": attempt,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            "exception": trace_exception.clone(),
                        }),
                    );
                }
            } else if has_deliverable_frame {
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_success",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                    }),
                );
                return Some(axum::response::Response::from_parts(
                    response_parts,
                    axum::body::Body::from(response_bytes),
                ));
            } else {
                let empty_failure = local_empty_contract_failure
                    .as_ref()
                    .unwrap_or(&last_failure);
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_attempt_empty",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "exception": empty_failure.trace_exception(app, wire, state),
                    }),
                );
                if super::reasoning_replay::is_contract_error(
                    empty_failure.status_code,
                    empty_failure.text.as_bytes(),
                ) {
                    let failed_route = empty_failure
                        .failed_deployment_id
                        .clone()
                        .or_else(|| selected_for_attempt.clone())
                        .unwrap_or_else(|| state.active_route_id.clone());
                    let excluded =
                        exclude_continuation_poll_route(&mut active_request, state, failed_route);
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_route_excluded",
                        json!({
                            "poll_attempt": attempt,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            "excluded_deployment_ids": excluded,
                            "exception": empty_failure.trace_exception(app, wire, state),
                        }),
                    );
                    opening_contract_unhandled = false;
                } else if !super::streaming_recovery::route_recovery_poll_keep_going_for(
                    empty_failure.status_code,
                    empty_failure.text.as_bytes(),
                    &app.settings,
                ) {
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_terminal_error",
                        json!({
                            "poll_attempt": attempt,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            "exception": empty_failure.trace_exception(app, wire, state),
                        }),
                    );
                    break;
                }
            }
        } else {
            let status = response.status().as_u16();
            let retry_after = super::recovery::retry_after_header(response.headers());
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap_or_default();
            let previous_failure = last_failure.clone();
            last_failure = ContinuationFailure::http(status, &bytes)
                .for_route(app, selected_for_attempt.as_deref());
            last_failure.retry_after = retry_after;
            let failed_route_for_attempt = selected_for_attempt
                .clone()
                .unwrap_or_else(|| state.active_route_id.clone());
            state.last_diagnostic_status = status;
            state.last_diagnostic_text = String::from_utf8_lossy(&bytes).into_owned();
            let lower_text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
            if opening_contract_unhandled
                && super::streaming_error_fallback::no_deployments_available_error(&lower_text)
                && super::reasoning_replay::is_contract_error(
                    previous_failure.status_code,
                    previous_failure.text.as_bytes(),
                )
            {
                local_empty_contract_failure = Some(previous_failure);
            }
            opening_contract_unhandled = false;
            let trace_exception = last_failure.trace_exception(app, wire, state);
            if super::trace_details::context_size_error(&lower_text) {
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_context_size_error",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "exception": trace_exception.clone(),
                    }),
                );
                break;
            }
            if super::reasoning_replay::is_encrypted_replay_refused(status, &bytes)
                && let Some(outcome) =
                    super::reasoning_replay::with_encrypted_replay_stripped(&active_request)
            {
                let dropped_items = outcome.dropped_items;
                let repaired_items = outcome.repaired_items;
                active_request = outcome.body;
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_encrypted_replay_stripped",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "dropped_items": dropped_items,
                        "repaired_items": repaired_items,
                        "exception": trace_exception.clone(),
                    }),
                );
            }
            let mut route_excluded = false;
            if let Some(previous) = local_empty_contract_failure.as_ref() {
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_attempt_empty",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "exception": previous.trace_exception(app, wire, state),
                    }),
                );
                let failed_route = previous
                    .failed_deployment_id
                    .clone()
                    .or_else(|| selected_for_attempt.clone())
                    .unwrap_or_else(|| state.active_route_id.clone());
                let excluded =
                    exclude_continuation_poll_route(&mut active_request, state, failed_route);
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_route_excluded",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "excluded_deployment_ids": excluded,
                        "exception": previous.trace_exception(app, wire, state),
                    }),
                );
                route_excluded = true;
            } else if super::reasoning_replay::is_contract_error(status, &bytes) {
                let excluded = exclude_continuation_poll_route(
                    &mut active_request,
                    state,
                    failed_route_for_attempt,
                );
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_route_excluded",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "excluded_deployment_ids": excluded,
                        "exception": trace_exception.clone(),
                    }),
                );
                route_excluded = true;
            }
            if !route_excluded
                && !super::streaming_recovery::route_recovery_poll_keep_going_for(
                    status,
                    &bytes,
                    &app.settings,
                )
            {
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_terminal_error",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "exception": trace_exception.clone(),
                    }),
                );
                break;
            }
            if !route_excluded {
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_attempt_failed",
                    json!({
                        "poll_attempt": attempt,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        "exception": trace_exception.clone(),
                    }),
                );
            }
        }
        let last_reason = super::trace_details::trace_reason(
            last_failure.status_code,
            last_failure.text.as_bytes(),
        );
        let last_no_deployments = super::streaming_error_fallback::no_deployments_available_error(
            &last_failure.text.to_ascii_lowercase(),
        );
        if channel_refused_single_route
            && attempt as u64 >= super::streaming_recovery::CHANNEL_REFUSED_SINGLE_ROUTE_ROUNDS
        {
            record_continuation_trace(
                app,
                trace_context,
                "route_recovery_poll_channel_refused_exhausted",
                json!({
                    "poll_attempt": attempt,
                    "configured_deployment_ids": configured_deployment_ids,
                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                    "exception": exception,
                }),
            );
            break;
        }
        if refusal_about_the_body {
            record_continuation_trace(
                app,
                trace_context,
                "route_recovery_poll_single_route_refused_the_body",
                json!({
                    "poll_attempt": attempt,
                    "configured_deployment_ids": configured_deployment_ids,
                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                    "exception": last_failure.text,
                }),
            );
            break;
        }
        let mut excluded_after_attempt: std::collections::BTreeSet<String> =
            crate::responses_request::request_excluded_deployment_ids(Some(&active_request))
                .into_iter()
                .collect();
        if single_route_group
            && last_no_deployments
            && !opening_refusal_was_a_cap
            && last_reason != "model-concurrency-limit"
            && super::streaming_recovery::router_cooldown_seconds(&last_failure.text) <= 0.0
            && !opening_was_local_stream_timeout
            && let Some(selected) = selected_for_attempt.as_ref()
        {
            excluded_after_attempt.insert(selected.clone());
        }
        if single_route_group
            && !network_recovery
            && configured_deployment_ids
                .iter()
                .all(|id| excluded_after_attempt.contains(id))
            && excluded_after_attempt
                .difference(&excluded_before_attempt)
                .next()
                .is_some()
            && last_no_deployments
        {
            record_continuation_trace(
                app,
                trace_context,
                "route_recovery_poll_single_route_exhausted",
                json!({
                    "poll_attempt": attempt,
                    "configured_deployment_ids": configured_deployment_ids,
                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                    "exception": {
                        "status_code": last_failure.status_code,
                        "message": last_failure.text,
                    },
                }),
            );
            break;
        }
        if single_route_group
            && !opening_refusal_was_a_cap
            && last_reason != "model-concurrency-limit"
            && last_no_deployments
            && continuation_cooldown_wait(app, &state.route_group, &active_request, false).is_none()
        {
            let router_seconds =
                super::streaming_recovery::router_cooldown_seconds(&last_failure.text);
            if router_seconds > 0.0 && !opening_was_local_stream_timeout {
                if !network_recovery
                    && router_cooldown_waits as u64 >= ROUTE_RECOVERY_ROUTER_COOLDOWN_WAITS
                {
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_router_cooldown_exhausted",
                        json!({
                            "poll_attempt": attempt,
                            "router_cooldown_waits": router_cooldown_waits,
                            "configured_deployment_ids": configured_deployment_ids,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        }),
                    );
                    break;
                }
                router_cooldown_waits += 1;
                router_cooldown_delay_seconds = router_seconds.clamp(1.0, 120.0);
                record_continuation_trace(
                    app,
                    trace_context,
                    "route_recovery_poll_router_cooldown_wait",
                    json!({
                        "poll_attempt": attempt,
                        "wait_seconds": router_cooldown_delay_seconds,
                        "router_cooldown_waits": router_cooldown_waits,
                        "configured_deployment_ids": configured_deployment_ids,
                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                    }),
                );
            } else {
                single_route_empty_pool_rounds += 1;
                if !network_recovery
                    && single_route_empty_pool_rounds as u64 >= SINGLE_ROUTE_EMPTY_POOL_ROUNDS
                {
                    record_continuation_trace(
                        app,
                        trace_context,
                        "route_recovery_poll_single_route_cannot_progress",
                        json!({
                            "poll_attempt": attempt,
                            "configured_deployment_ids": configured_deployment_ids,
                            "empty_pool_rounds": single_route_empty_pool_rounds,
                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                        }),
                    );
                    break;
                }
            }
        }
        let mut delay = deadline.map_or(interval, |deadline| {
            interval.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
        });
        if router_cooldown_delay_seconds > 0.0 {
            let planned = std::time::Duration::from_secs_f64(router_cooldown_delay_seconds);
            router_cooldown_delay_seconds = 0.0;
            delay = deadline.map_or(planned, |deadline| {
                planned.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
            });
        }
        if delay.is_zero() {
            continue;
        }
        record_continuation_trace(
            app,
            trace_context,
            "route_recovery_poll_next_attempt_scheduled",
            json!({
                "poll_attempt": attempt,
                "poll_interval_seconds": delay.as_secs_f64(),
                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
            }),
        );
        if let Some(key) = publish_continuation_recovery_state(
            app,
            &active_request,
            crate::responses_request::request_target_order(Some(&active_request)),
            state,
            "waiting",
            attempt,
            recovery_started,
            max_seconds.as_secs_f64(),
            delay.as_secs_f64(),
            attempt_timeout_seconds,
            &last_failure,
            None,
            None,
            wire,
        ) {
            registration.key = Some(key);
        }
        let mut sleeps = Box::pin(
            super::streaming_recovery::sleep_route_recovery_poll_interval(
                delay.as_secs_f64(),
                attempt,
                wire,
                "interval",
                false,
            ),
        );
        while let Some(chunk) = sleeps.next().await {
            keepalives.send(chunk.to_vec()).await.ok()?;
        }
    }
    record_continuation_trace(
        app,
        trace_context,
        "native_stream_continuation_recovery_poll_error",
        json!({
            "round": round_number,
            "deployment_id": state.active_route_id,
            "model": model,
            "exception": exception,
        }),
    );
    None
}

/// Port of `_should_return_route_recovery_stream` for continuation resume
/// failures: only failures a fallback round can act on with a non-`error`
/// recovery policy open a recovery window.  A parameter refusal (`error`)
/// ends the turn on its cause instead of polling the pool until max_seconds.
fn continuation_poll_allowed_with_settings(
    payload: &Value,
    status: u16,
    error_bytes: &[u8],
    settings: Option<&crate::runtime::Runtime>,
) -> bool {
    if payload.get("stream").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if !super::streaming_error_fallback::supports(payload) {
        return false;
    }
    if super::streaming_recovery::request_body_size_rejected(payload) {
        return false;
    }
    if super::trace_details::request_body_size_rejection(
        status,
        &String::from_utf8_lossy(error_bytes).to_ascii_lowercase(),
    ) {
        return false;
    }
    // `_is_route_recovery_poll_error`: a reachable route gave a definite,
    // unusable answer. Model-not-found may try one sibling above, but polling
    // the pool cannot give it a model it does not serve.
    let lower = String::from_utf8_lossy(error_bytes).to_ascii_lowercase();
    if status == 404
        && (lower.contains("model_not_found")
            || (lower.contains("model")
                && [
                    "not found",
                    "does not exist",
                    "not supported",
                    "unsupported",
                    "unknown",
                ]
                .iter()
                .any(|marker| lower.contains(marker))))
    {
        return false;
    }
    let recovery_policy = settings.map_or_else(
        || super::trace_details::recovery_policy(status, error_bytes),
        |settings| super::trace_details::recovery_policy_for(status, error_bytes, settings),
    );
    if recovery_policy == "error" {
        return false;
    }
    let is_contract_error = super::reasoning_replay::is_contract_error(status, error_bytes);
    if !is_contract_error
        && !super::streaming_error_fallback::is_eligible_response(status, error_bytes, payload)
    {
        return false;
    }
    true
}

#[cfg(test)]
fn continuation_poll_allowed(payload: &Value, status: u16, error_bytes: &[u8]) -> bool {
    continuation_poll_allowed_with_settings(payload, status, error_bytes, None)
}

#[allow(clippy::too_many_arguments)]
async fn continuation_fallback_or_recover(
    mut fallback_payload: Value,
    delivered_text: &str,
    require_visible_text: bool,
    wire: Wire,
    state: &mut ContinuationRouteState,
    retry: &super::stream::StreamingRetry,
    app: &crate::Shared,
    trace_context: &Value,
    round_number: usize,
    model: &str,
    keepalives: &mpsc::Sender<Vec<u8>>,
    exception: Value,
) -> Option<(axum::response::Response, bool)> {
    apply_current_selected_deployment_to_payload(&mut fallback_payload, state, app);
    let mut excluded: std::collections::BTreeSet<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(&fallback_payload))
            .into_iter()
            .collect();
    excluded.extend(state.excluded_route_ids.iter().cloned());
    if !state.active_route_id.is_empty() {
        excluded.insert(state.active_route_id.clone());
    }
    state.excluded_route_ids = excluded.clone();
    write_excluded_ids(&mut fallback_payload, &excluded);
    if let Some(object) = fallback_payload.as_object_mut() {
        object.remove(crate::responses_request::VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY);
        object.remove("model_info");
    }

    let failed_route = state.active_route_id.clone();
    let (response, selected) = retry(&failed_route, Some(fallback_payload.clone())).await;
    if response.status().is_success() {
        if let Some(selected) = selected {
            state.active_route_id = selected;
        }
        record_continuation_trace(
            app,
            trace_context,
            "native_stream_continuation_failover",
            json!({
                "round": round_number,
                "deployment_id": failed_route,
                "model": model,
                "exception": exception,
            }),
        );
        return Some((response, false));
    }
    if let Some(selected) = selected.as_ref() {
        state.active_route_id = selected.clone();
    }

    let status = response.status().as_u16();
    let retry_after = super::recovery::retry_after_header(response.headers());
    let fallback_bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let mut poll_exception = if status == 0 {
        json!({
            "status_code": 503,
            "reason": exception.get("reason").cloned().unwrap_or(json!("other")),
            "text": exception.get("text").cloned().unwrap_or(Value::Null),
        })
    } else {
        json!({
            "status_code": status,
            "reason": super::trace_details::trace_reason(status, &fallback_bytes),
            "text": String::from_utf8_lossy(&fallback_bytes),
        })
    };
    if let Some(selected) = selected.as_deref() {
        poll_exception["failed_deployment_id"] = json!(selected);
        if let Some(route) = app
            .config
            .read()
            .unwrap()
            .routes
            .iter()
            .find(|route| route.id == selected)
        {
            poll_exception["failed_deployment_order"] = json!(route.retry_order);
        }
    }
    let recovery_max_seconds = super::poll::limits(&app.settings, &fallback_payload)
        .0
        .as_secs_f64();
    if recovery_max_seconds <= 0.0
        || !continuation_poll_allowed_with_settings(
            &fallback_payload,
            status,
            &fallback_bytes,
            Some(&app.settings),
        )
    {
        record_continuation_trace(
            app,
            trace_context,
            "native_stream_continuation_error",
            json!({
                "round": round_number,
                "deployment_id": failed_route,
                "model": model,
                "exception": poll_exception,
            }),
        );
        return None;
    }
    if let Some(next) = continuation_route_recovery_poll(
        &fallback_payload,
        delivered_text,
        require_visible_text,
        wire,
        state,
        retry,
        app,
        trace_context,
        round_number,
        model,
        keepalives,
        poll_exception.clone(),
        retry_after,
    )
    .await
    {
        return Some((next, true));
    }

    record_continuation_trace(
        app,
        trace_context,
        "native_stream_continuation_error",
        json!({
            "round": round_number,
            "deployment_id": failed_route,
            "model": model,
            "exception": poll_exception,
        }),
    );
    None
}

/// Port of `resume_on_a_sibling_route` in `stream_continuation.py`.
#[allow(clippy::too_many_arguments)]
async fn continuation_resume_on_a_sibling_route(
    request: &Value,
    delivered_text: &str,
    require_visible_text: bool,
    stream_idle_timeout_seconds: f64,
    wire: Wire,
    state: &mut ContinuationRouteState,
    retry: &super::stream::StreamingRetry,
    app: &crate::Shared,
    trace_context: &Value,
    round_number: usize,
    model: &str,
    keepalives: &mpsc::Sender<Vec<u8>>,
    exception: Value,
    allow_without_sibling: bool,
) -> Option<(axum::response::Response, bool)> {
    let mut active_payload =
        continuation_request_payload(request, delivered_text, require_visible_text, wire)?;
    // Apply the selected-deployment marker before reading verified/excluded
    // ids, just like the original `_apply_current_selected_deployment_to_request`.
    apply_current_selected_deployment_to_payload(&mut active_payload, state, app);
    let verified_ids =
        crate::responses_request::request_verified_fallback_deployment_ids(Some(&active_payload));
    if verified_ids.is_empty() && state.active_route_id.trim().is_empty() {
        return None;
    }
    if !verified_ids.is_empty() {
        let mut excluded: std::collections::BTreeSet<String> =
            crate::responses_request::request_excluded_deployment_ids(Some(&active_payload))
                .into_iter()
                .collect();
        excluded.extend(verified_ids);
        write_excluded_ids(&mut active_payload, &excluded);
    }
    let mut excluded: std::collections::BTreeSet<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(&active_payload))
            .into_iter()
            .collect();
    if !state.active_route_id.is_empty() {
        excluded.insert(state.active_route_id.clone());
        write_excluded_ids(&mut active_payload, &excluded);
    }
    if !allow_without_sibling
        && !another_candidate_route_is_configured(app, &state.route_group, &excluded)
    {
        return None;
    }
    let resume = continuation_request_payload(request, delivered_text, require_visible_text, wire)?;
    let mut fallback_source = active_payload.clone();
    fallback_source["messages"] = resume["messages"].clone();
    fallback_source["stream"] = Value::Bool(true);
    fallback_source["stream_idle_timeout_seconds"] = json!(stream_idle_timeout_seconds);

    continuation_fallback_or_recover(
        fallback_source,
        delivered_text,
        require_visible_text,
        wire,
        state,
        retry,
        app,
        trace_context,
        round_number,
        model,
        keepalives,
        exception,
    )
    .await
}

pub(super) fn stream_options_include_usage(request_data: &Value) -> bool {
    request_data
        .get("stream_options")
        .and_then(Value::as_object)
        .and_then(|options| options.get("include_usage"))
        == Some(&Value::Bool(true))
}

/// Combine the token counts from distinct upstream calls, including details.
/// Mirrors `_sum_chat_token_usage`: only integer fields ending in
/// `tokens` accumulate, and nested `*_tokens_details` objects merge
/// recursively.
pub(super) fn sum_chat_token_usage(total: &mut Map<String, Value>, usage: &Value) {
    let Some(usage) = usage.as_object() else {
        return;
    };
    for (key, value) in usage {
        if key.ends_with("tokens") {
            // Python's exact-int check excludes bools and floats; serde_json
            // represents those as separate variants, so as_i64 is enough.
            if let Some(number) = value.as_i64() {
                let current = total.get(key).and_then(Value::as_i64).unwrap_or(0);
                total.insert(key.clone(), json!(current.saturating_add(number)));
            }
        } else if key.ends_with("_tokens_details") && value.is_object() {
            let entry = total
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Some(details) = entry.as_object_mut() {
                sum_chat_token_usage(details, value);
            }
        }
    }
}

/// The output-token count reported by a terminal event, from either wire
/// shape (`response.usage` on Responses events, top-level `usage` on Chat).
pub(super) fn native_stream_usage_output_tokens(value: &Value) -> Option<u64> {
    let usage = value
        .pointer("/response/usage")
        .filter(|usage| usage.is_object())
        .or_else(|| value.get("usage").filter(|usage| usage.is_object()))?;
    let raw = usage
        .get("output_tokens")
        .filter(|value| value.is_number())
        .or_else(|| {
            usage
                .get("completion_tokens")
                .filter(|value| value.is_number())
        })?;
    if let Some(number) = raw.as_u64() {
        Some(number)
    } else if let Some(number) = raw.as_i64() {
        (number >= 0).then_some(number as u64)
    } else {
        raw.as_f64()
            .filter(|number| number.is_finite() && *number >= 0.0)
            .map(|number| number as u64)
    }
}

/// True when this request was built by a continuation round.  A round is
/// dispatched through the same delivery path as any other request, and its
/// prompt ends with the resume instruction.  The outer round loop owns the
/// continuation, so a delivery carrying that prompt must not start another.
pub(super) fn request_is_continuation_round(request_data: &Value) -> bool {
    request_data
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.last())
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        == Some(CONTINUATION_INSTRUCTION)
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// Keep a last text delta separate from the finish reason a continuation may
/// withhold.  Mirrors `_split_chat_finish_chunk`.  `None` means the frame
/// carries no delta worth releasing and stays whole.
pub(super) fn split_chat_finish_chunk(value: &Value) -> Option<(Value, Value)> {
    let choices = value.get("choices")?.as_array()?;
    if choices.len() != 1 {
        return None;
    }
    let choice = choices[0].as_object()?;
    let delta = choice.get("delta")?.as_object()?;
    if !delta.values().any(json_truthy) {
        return None;
    }
    let mut visible = value.clone();
    let visible_object = visible.as_object_mut()?;
    visible_object.remove("usage");
    let mut visible_choice = choice.clone();
    visible_choice.insert("finish_reason".into(), Value::Null);
    visible_object.insert(
        "choices".into(),
        Value::Array(vec![Value::Object(visible_choice)]),
    );
    let mut terminal = value.clone();
    let terminal_object = terminal.as_object_mut()?;
    let mut terminal_choice = choice.clone();
    terminal_choice.insert("delta".into(), Value::Object(Map::new()));
    terminal_choice.insert("logprobs".into(), Value::Null);
    terminal_object.insert(
        "choices".into(),
        Value::Array(vec![Value::Object(terminal_choice)]),
    );
    Some((visible, terminal))
}

pub(super) fn chat_chunk_terminal(value: &Value) -> bool {
    value
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            choices.iter().any(|choice| {
                choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .is_some_and(|reason| !reason.is_empty())
            })
        })
}

pub(super) fn chat_has_tool_call_activity(value: &Value) -> bool {
    fn walk(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().any(walk),
            Value::Object(item) => {
                if item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.contains("tool_call") || kind == "function_call")
                {
                    return true;
                }
                for key in ["tool_calls", "function_call"] {
                    if item.get(key).is_some_and(json_truthy) {
                        return true;
                    }
                }
                item.values().any(walk)
            }
            _ => false,
        }
    }
    walk(value)
}

/// Serialize one Chat event the way the SSE writer does: `data: <json>` and a
/// blank line.  Only used for synthesized or re-labeled continuation frames.
pub(super) fn chat_sse_frame(value: &Value) -> Vec<u8> {
    format!("data: {value}\n\n").into_bytes()
}

/// Frame ranges (without separators) inside a fully buffered SSE body.
#[cfg(test)]
pub(super) fn sse_frame_ranges(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while let Some((length, separator)) = super::sse_separator(&bytes[start..]) {
        ranges.push((start, start + length));
        start += length + separator;
    }
    if start < bytes.len() {
        ranges.push((start, bytes.len()));
    }
    ranges
}

/// The visible answer text in one native Anthropic Messages event.
pub(super) fn messages_delta_text(value: &Value) -> String {
    if value.get("type").and_then(Value::as_str) != Some("content_block_delta") {
        return String::new();
    }
    let delta = &value["delta"];
    if delta.get("type").and_then(Value::as_str) != Some("text_delta") {
        return String::new();
    }
    delta
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Serialize one Anthropic Messages SSE event the way the original
/// `_anthropic_sse._sse_block` does: an `event:` line plus one `data:` line.
pub(super) fn messages_sse_frame(value: &Value) -> Vec<u8> {
    let event = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    format!("event: {event}\ndata: {value}\n\n").into_bytes()
}

fn continuation_idle_timeout(request: &Value, app: &crate::Shared) -> Option<std::time::Duration> {
    let mut body = request.clone();
    super::stream::Timers::new_cached(&app.settings, &mut body, true).gap()
}

/// Read one continuation response incrementally: every complete SSE frame is
/// yielded as soon as the upstream delivers it.  The original async generator
/// forwards each chunk it reads instead of waiting for the round's whole body.
fn continuation_body_frames(
    response: axum::response::Response,
    idle_timeout: Option<std::time::Duration>,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, (&'static str, Option<u16>)>> {
    async_stream::stream! {
        let mut body = response.into_body().into_data_stream();
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let next = match idle_timeout {
                Some(duration) => tokio::time::timeout(duration, body.next()).await,
                None => Ok(body.next().await),
            };
            match next {
                Ok(Some(Ok(bytes))) => {
                    pending.extend_from_slice(&bytes);
                    let mut consumed = 0usize;
                    while let Some((length, separator)) =
                        super::sse_separator(&pending[consumed..])
                    {
                        let end = consumed + length;
                        yield Ok(pending[consumed..end].to_vec());
                        consumed = end + separator;
                    }
                    if consumed > 0 {
                        pending.drain(..consumed);
                    }
                }
                Ok(Some(Err(_))) => {
                    yield Err(("upstream_stream_read_error", None));
                    return;
                }
                Ok(None) => {
                    if !pending.is_empty() {
                        yield Ok(pending);
                    }
                    return;
                }
                Err(_) => {
                    yield Err(("stream_idle_timeout", Some(504)));
                    return;
                }
            }
        }
    }
}

/// Forward one client-visible frame through the same channel that carries the
/// recovery keepalives, so `with_recovery_keepalives` delivers it at once.
async fn push_continuation_frame(keepalives: &mpsc::Sender<Vec<u8>>, frame: Vec<u8>) {
    let _ = keepalives.send(frame).await;
}

fn stream_chunk_failure(value: &Value) -> Option<serde_json::Value> {
    let error = super::streaming_recovery::stream_chunk_error(value)?;
    Some(super::streaming_recovery::stream_chunk_error_trace_exception(&error))
}

/// Run every continuation round for a native Anthropic Messages answer that
/// reached its output ceiling.  Client-visible frames go through `keepalives`
/// as soon as the upstream yields them; the returned vector is empty.
#[allow(clippy::too_many_arguments)]
pub(super) async fn continue_after_ceiling_messages(
    keepalives: mpsc::Sender<Vec<u8>>,
    request: &Value,
    delivered_text: &str,
    require_visible_text: bool,
    anthropic_index_offset: usize,
    answered_output_tokens: Option<u64>,
    retry: &super::stream::StreamingRetry,
    route_id: &str,
    model: &str,
    app: &crate::Shared,
    trace_context: &Value,
) -> Vec<Vec<u8>> {
    let frames = Vec::new();
    if answer_concluded_its_structure(delivered_text) {
        record_continuation_trace(
            app,
            trace_context,
            "native_stream_continuation_declined",
            json!({
                "reason": "answer_concluded",
                "delivered_chars": delivered_text.chars().count(),
            }),
        );
    }
    let mut seen_text = delivered_text.to_owned();
    let mut visible_text_seen = text_has_visible_content(delivered_text);
    let mut next_anthropic_index = anthropic_index_offset as u64;
    let mut cumulative_output_tokens = answered_output_tokens;
    let max_rounds = max_continuation_rounds(app);
    let mut continuation_error: Option<String> = None;
    let mut round_number = 1usize;
    let mut state = ContinuationRouteState::new(route_id, request, app);
    let stream_idle_timeout_seconds = continuation_idle_timeout(request, app)
        .unwrap_or_else(|| std::time::Duration::from_secs(120))
        .as_secs_f64();

    'rounds: while round_number <= max_rounds {
        let Some(payload) =
            continuation_request_payload(request, &seen_text, require_visible_text, Wire::Messages)
        else {
            break;
        };
        let payload =
            continuation_route_payload(payload, &state.active_route_id, &state.excluded_route_ids);
        record_continuation_trace(
            app,
            trace_context,
            "native_stream_continuation_start",
            json!({
                "round": round_number,
                "retry_original": !text_has_visible_content(&seen_text),
                "delivered_chars": seen_text.chars().count(),
                "deployment_id": state.active_route_id,
                "model": model,
            }),
        );
        let (mut response, selected) = retry(&state.active_route_id, Some(payload)).await;
        if let Some(selected) = selected {
            state.active_route_id = selected;
        }
        let mut route_recovery_poll = false;
        let mut round_text = String::new();
        let mut round_ceiling_hit: bool;
        let mut final_message_delta: Option<Value>;
        let mut final_terminal: Option<Value>;
        let mut round_output_tokens: Option<u64>;
        let mut released = false;

        loop {
            if !response.status().is_success() {
                let status = response.status().as_u16();
                let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap_or_default();
                let exception_detail = json!({
                    "status_code": status,
                    "reason": super::trace_details::trace_reason(status, &bytes),
                    "text": String::from_utf8_lossy(&bytes),
                });
                let delivered = seen_text.clone();
                let resumed = continuation_resume_on_a_sibling_route(
                    request,
                    &delivered,
                    require_visible_text,
                    stream_idle_timeout_seconds,
                    Wire::Messages,
                    &mut state,
                    retry,
                    app,
                    trace_context,
                    round_number,
                    model,
                    &keepalives,
                    exception_detail,
                    true,
                )
                .await;
                let Some((next, from_poll)) = resumed else {
                    continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                    break 'rounds;
                };
                route_recovery_poll = from_poll;
                response = next;
                continue;
            }
            let idle_timeout = continuation_idle_timeout(request, app);
            let mut body_frames = Box::pin(continuation_body_frames(response, idle_timeout));
            let mut chunk_error: Option<Value> = None;
            let mut read_failure: Option<(&'static str, Option<u16>)> = None;
            round_ceiling_hit = false;
            final_message_delta = None;
            final_terminal = None;
            round_output_tokens = None;
            let mut round_visible = false;
            let mut anthropic_indices: std::collections::HashMap<u64, u64> =
                std::collections::HashMap::new();
            let mut open_indices: std::collections::BTreeSet<u64> =
                std::collections::BTreeSet::new();
            while let Some(item) = body_frames.next().await {
                let frame_bytes = match item {
                    Ok(frame) => frame,
                    Err(failure) => {
                        read_failure = Some(failure);
                        break;
                    }
                };
                let Some(mut value) = super::replay::frame_json(&frame_bytes) else {
                    continue;
                };
                if super::streaming_recovery::is_keepalive(&frame_bytes) {
                    push_continuation_frame(&keepalives, frame_bytes).await;
                    continue;
                }
                if let Some(error) = stream_chunk_failure(&value) {
                    chunk_error = Some(error);
                    break;
                }
                let kind = value
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match kind.as_str() {
                    "message_delta" => {
                        if let Some(tokens) = value
                            .get("usage")
                            .and_then(|usage| usage.get("output_tokens"))
                            .and_then(Value::as_u64)
                        {
                            round_output_tokens = Some(tokens);
                        }
                        if native_stream_output_limit_reason(&value).is_some() {
                            round_ceiling_hit = true;
                        } else {
                            final_message_delta = Some(value);
                        }
                        continue;
                    }
                    "message_stop" => {
                        if !round_ceiling_hit {
                            final_terminal = Some(value);
                        }
                        continue;
                    }
                    "content_block_start" | "content_block_delta" | "content_block_stop" => {}
                    _ => continue,
                }
                let Some(index) = value.get("index").and_then(Value::as_u64) else {
                    continue;
                };
                if kind == "content_block_start" {
                    anthropic_indices.insert(index, next_anthropic_index);
                    next_anthropic_index += 1;
                    open_indices.insert(anthropic_indices[&index]);
                }
                let Some(mapped) = anthropic_indices.get(&index).copied() else {
                    continue;
                };
                value["index"] = json!(mapped);
                if kind == "content_block_stop" {
                    open_indices.remove(&mapped);
                }
                if kind == "content_block_delta"
                    && value.pointer("/delta/type").and_then(Value::as_str) == Some("text_delta")
                {
                    let text = value
                        .pointer("/delta/text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    round_text.push_str(text);
                    if text_has_visible_content(text) {
                        round_visible = true;
                    }
                }
                released = true;
                push_continuation_frame(&keepalives, messages_sse_frame(&value)).await;
            }
            for index in open_indices.into_iter() {
                push_continuation_frame(
                    &keepalives,
                    messages_sse_frame(&json!({"type": "content_block_stop", "index": index})),
                )
                .await;
            }
            visible_text_seen = visible_text_seen || round_visible;
            if require_visible_text
                && !visible_text_seen
                && (final_terminal.is_some() || round_ceiling_hit)
            {
                if !route_recovery_poll && state.hops_used < max_rounds {
                    state.hops_used += 1;
                    let delivered = format!("{seen_text}{round_text}");
                    let resumed = continuation_resume_on_a_sibling_route(
                        request,
                        &delivered,
                        require_visible_text,
                        stream_idle_timeout_seconds,
                        Wire::Messages,
                        &mut state,
                        retry,
                        app,
                        trace_context,
                        round_number,
                        model,
                        &keepalives,
                        json!({"reason": "empty_completion"}),
                        false,
                    )
                    .await;
                    if let Some((next, from_poll)) = resumed {
                        route_recovery_poll = from_poll;
                        response = next;
                        continue;
                    }
                }
                continuation_error = Some(NO_VISIBLE_TEXT_ERROR.to_owned());
                break 'rounds;
            }
            if final_terminal.is_some() || round_ceiling_hit {
                break;
            }
            let exception_detail = chunk_error.clone().unwrap_or_else(|| match read_failure {
                Some((reason, status)) => json!({"reason": reason, "status_code": status}),
                None => json!({"reason": "upstream_stream_incomplete"}),
            });
            record_continuation_trace(
                app,
                trace_context,
                "native_stream_continuation_stream_error",
                json!({
                    "round": round_number,
                    "deployment_id": state.active_route_id,
                    "model": model,
                    "exception": exception_detail,
                }),
            );
            if matches!(read_failure, Some(("stream_idle_timeout", _)))
                && super::recovery::record_idle_timeout(app, &state.active_route_id, request, false)
                    .is_error()
            {
                continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                break 'rounds;
            }
            if route_recovery_poll {
                record_continuation_trace(
                    app,
                    trace_context,
                    "native_stream_continuation_recovery_poll_error",
                    json!({
                        "round": round_number,
                        "deployment_id": state.active_route_id,
                        "model": model,
                        "exception": exception_detail,
                    }),
                );
                continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                break 'rounds;
            }
            let delivered = format!("{seen_text}{round_text}");
            let resumed = continuation_resume_on_a_sibling_route(
                request,
                &delivered,
                require_visible_text,
                stream_idle_timeout_seconds,
                Wire::Messages,
                &mut state,
                retry,
                app,
                trace_context,
                round_number,
                model,
                &keepalives,
                exception_detail,
                false,
            )
            .await;
            match resumed {
                Some((next, from_poll)) => {
                    route_recovery_poll = from_poll;
                    response = next;
                    continue;
                }
                None => {
                    continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                    break 'rounds;
                }
            }
        }

        if let Some(tokens) = round_output_tokens {
            cumulative_output_tokens =
                Some(cumulative_output_tokens.unwrap_or(0).saturating_add(tokens));
        }
        let mut terminal_bytes: Option<Vec<u8>> = None;
        if let Some(terminal) = final_terminal.as_ref() {
            if let Some(delta) = final_message_delta.as_ref() {
                let mut delta = delta.clone();
                if let Some(total) = cumulative_output_tokens
                    && let Some(object) = delta.as_object_mut()
                {
                    let mut usage = object
                        .get("usage")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    usage.insert("output_tokens".into(), json!(total));
                    object.insert("usage".into(), Value::Object(usage));
                }
                push_continuation_frame(&keepalives, messages_sse_frame(&delta)).await;
            }
            terminal_bytes = Some(messages_sse_frame(terminal));
        }
        if !released {
            if let Some(terminal_bytes) = terminal_bytes {
                record_continuation_trace(
                    app,
                    trace_context,
                    "native_stream_continuation_complete",
                    json!({
                        "round": round_number,
                        "delivered_chars": seen_text.chars().count(),
                        "rounds": round_number,
                    }),
                );
                push_continuation_frame(&keepalives, terminal_bytes).await;
                return frames;
            }
            record_continuation_trace(
                app,
                trace_context,
                "native_stream_continuation_empty",
                json!({"round": round_number}),
            );
            continuation_error =
                Some("The continuation reached the output limit without adding text.".to_owned());
            break;
        }
        seen_text.push_str(&round_text);
        if !round_ceiling_hit {
            record_continuation_trace(
                app,
                trace_context,
                "native_stream_continuation_done",
                json!({
                    "round": round_number,
                    "delivered_chars": seen_text.chars().count(),
                    "rounds": round_number,
                }),
            );
            if let Some(terminal_bytes) = terminal_bytes {
                push_continuation_frame(&keepalives, terminal_bytes).await;
            }
            return frames;
        }
        round_number += 1;
    }
    if continuation_error.is_none() && max_rounds > 0 {
        continuation_error = Some("Every continuation round reached the output limit.".to_owned());
    }
    if let Some(error) = continuation_error {
        let message = format!("The answer is incomplete. {error}");
        push_continuation_frame(
            &keepalives,
            super::stream::terminal(
                Wire::Messages,
                json!({"type": "server_error", "code": "upstream_stream_incomplete", "message": message}),
                None,
            )
            .to_vec(),
        )
        .await;
    }
    frames
}

/// Run every continuation round for an answer that reached its output ceiling.
/// Client-visible frames (including the released piece of the ceiling chunk
/// and the final terminal) go through `keepalives` as soon as the upstream
/// yields them; the returned vector is empty.
#[allow(clippy::too_many_arguments)]
pub(super) async fn continue_after_ceiling(
    keepalives: mpsc::Sender<Vec<u8>>,
    request: &Value,
    wire: Wire,
    ceiling_chunk: &Value,
    delivered_text: &str,
    require_visible_text: bool,
    retry: &super::stream::StreamingRetry,
    route_id: &str,
    model: &str,
    app: &crate::Shared,
    trace_context: &Value,
    usage_accounting: Option<&Value>,
) -> Vec<Vec<u8>> {
    let frames = Vec::new();
    if answer_concluded_its_structure(delivered_text) {
        record_continuation_trace(
            app,
            trace_context,
            "native_stream_continuation_declined",
            json!({
                "reason": "answer_concluded",
                "delivered_chars": delivered_text.chars().count(),
            }),
        );
    }
    if let Some((visible, _)) = split_chat_finish_chunk(ceiling_chunk) {
        push_continuation_frame(&keepalives, chat_sse_frame(&visible)).await;
    }
    let usage_source = usage_accounting.unwrap_or(ceiling_chunk);
    let mut aggregated_usage = Map::new();
    let mut saw_usage = false;
    if let Some(usage) = usage_source.get("usage").filter(|value| value.is_object()) {
        saw_usage = true;
        sum_chat_token_usage(&mut aggregated_usage, usage);
    }
    let chat_identity: Vec<(String, Value)> = ["id", "created", "model"]
        .iter()
        .filter_map(|key| {
            ceiling_chunk
                .get(*key)
                .filter(|value| !value.is_null())
                .map(|value| ((*key).to_owned(), value.clone()))
        })
        .collect();
    let max_rounds = max_continuation_rounds(app);
    let mut seen_text = delivered_text.to_owned();
    let mut visible_text_seen = text_has_visible_content(delivered_text);
    let mut round_number = 1usize;
    let mut continuation_error: Option<String> = None;
    let mut state = ContinuationRouteState::new(route_id, request, app);
    let stream_idle_timeout_seconds = continuation_idle_timeout(request, app)
        .unwrap_or_else(|| std::time::Duration::from_secs(120))
        .as_secs_f64();

    'rounds: while round_number <= max_rounds {
        let Some(payload) =
            continuation_request_payload(request, &seen_text, require_visible_text, wire)
        else {
            break;
        };
        let payload =
            continuation_route_payload(payload, &state.active_route_id, &state.excluded_route_ids);
        record_continuation_trace(
            app,
            trace_context,
            "native_stream_continuation_start",
            json!({
                "round": round_number,
                "retry_original": !text_has_visible_content(&seen_text),
                "delivered_chars": seen_text.chars().count(),
                "deployment_id": state.active_route_id,
                "model": model,
            }),
        );
        let (mut response, selected) = retry(&state.active_route_id, Some(payload)).await;
        if let Some(selected) = selected {
            state.active_route_id = selected;
        }
        let mut route_recovery_poll = false;
        let mut round_text = String::new();
        let mut round_ceiling_hit: bool;
        let mut final_terminal: Option<Value>;
        let mut released = false;
        let mut round_usage: Option<Value>;
        let mut round_failed: bool;

        loop {
            if !response.status().is_success() {
                let status = response.status().as_u16();
                let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap_or_default();
                let exception_detail = json!({
                    "status_code": status,
                    "reason": super::trace_details::trace_reason(status, &bytes),
                    "text": String::from_utf8_lossy(&bytes),
                });
                let delivered = seen_text.clone();
                let resumed = continuation_resume_on_a_sibling_route(
                    request,
                    &delivered,
                    require_visible_text,
                    stream_idle_timeout_seconds,
                    wire,
                    &mut state,
                    retry,
                    app,
                    trace_context,
                    round_number,
                    model,
                    &keepalives,
                    exception_detail,
                    true,
                )
                .await;
                let Some((next, from_poll)) = resumed else {
                    continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                    break 'rounds;
                };
                route_recovery_poll = from_poll;
                response = next;
                continue;
            }
            let idle_timeout = continuation_idle_timeout(request, app);
            let mut body_frames = Box::pin(continuation_body_frames(response, idle_timeout));
            let mut chunk_error: Option<Value> = None;
            let mut read_failure: Option<(&'static str, Option<u16>)> = None;
            round_ceiling_hit = false;
            final_terminal = None;
            round_usage = None;
            round_failed = false;
            while let Some(item) = body_frames.next().await {
                let frame_bytes = match item {
                    Ok(frame) => frame,
                    Err(failure) => {
                        read_failure = Some(failure);
                        break;
                    }
                };
                if super::streaming_recovery::is_keepalive(&frame_bytes) {
                    push_continuation_frame(&keepalives, frame_bytes).await;
                    continue;
                }
                let Some(mut value) = super::chat_payload(&frame_bytes) else {
                    continue;
                };
                if let Some(error) = stream_chunk_failure(&value) {
                    chunk_error = Some(error);
                    break;
                }
                for (key, identity) in &chat_identity {
                    if let Some(object) = value.as_object_mut() {
                        object.insert(key.clone(), identity.clone());
                    }
                }
                if let Some(usage) = value
                    .get("usage")
                    .filter(|value| value.is_object())
                    .cloned()
                {
                    round_usage = Some(usage);
                    if value
                        .get("choices")
                        .and_then(Value::as_array)
                        .is_none_or(|choices| choices.is_empty())
                    {
                        continue;
                    }
                    if let Some(object) = value.as_object_mut() {
                        object.insert("usage".into(), Value::Null);
                    }
                }
                if chat_has_tool_call_activity(&value) {
                    continuation_error =
                        Some("The continuation emitted an unexpected tool call.".to_owned());
                    round_failed = true;
                    break;
                }
                if native_stream_output_limit_reason(&value).is_some() {
                    round_ceiling_hit = true;
                    if let Some((visible, _)) = split_chat_finish_chunk(&value) {
                        round_text.push_str(&chat_delta_text(&visible));
                        push_continuation_frame(&keepalives, chat_sse_frame(&visible)).await;
                        released = true;
                    }
                    continue;
                }
                if chat_chunk_terminal(&value) {
                    if let Some((visible, terminal)) = split_chat_finish_chunk(&value) {
                        round_text.push_str(&chat_delta_text(&visible));
                        push_continuation_frame(&keepalives, chat_sse_frame(&visible)).await;
                        released = true;
                        final_terminal = Some(terminal);
                    } else {
                        final_terminal = Some(value);
                    }
                    continue;
                }
                round_text.push_str(&chat_delta_text(&value));
                released = true;
                push_continuation_frame(&keepalives, chat_sse_frame(&value)).await;
            }
            if let Some(usage) = round_usage.as_ref() {
                saw_usage = true;
                sum_chat_token_usage(&mut aggregated_usage, usage);
            }
            if round_failed {
                break 'rounds;
            }
            visible_text_seen = visible_text_seen || text_has_visible_content(&round_text);
            if require_visible_text
                && !visible_text_seen
                && (final_terminal.is_some() || round_ceiling_hit)
            {
                if !route_recovery_poll && state.hops_used < max_rounds {
                    state.hops_used += 1;
                    let delivered = format!("{seen_text}{round_text}");
                    let resumed = continuation_resume_on_a_sibling_route(
                        request,
                        &delivered,
                        require_visible_text,
                        stream_idle_timeout_seconds,
                        wire,
                        &mut state,
                        retry,
                        app,
                        trace_context,
                        round_number,
                        model,
                        &keepalives,
                        json!({"reason": "empty_completion"}),
                        false,
                    )
                    .await;
                    if let Some((next, from_poll)) = resumed {
                        route_recovery_poll = from_poll;
                        response = next;
                        continue;
                    }
                }
                continuation_error = Some(NO_VISIBLE_TEXT_ERROR.to_owned());
                break 'rounds;
            }
            if final_terminal.is_some() || round_ceiling_hit {
                break;
            }
            let exception_detail = chunk_error.clone().unwrap_or_else(|| match read_failure {
                Some((reason, status)) => json!({"reason": reason, "status_code": status}),
                None => json!({"reason": "upstream_stream_incomplete"}),
            });
            record_continuation_trace(
                app,
                trace_context,
                "native_stream_continuation_stream_error",
                json!({
                    "round": round_number,
                    "deployment_id": state.active_route_id,
                    "model": model,
                    "exception": exception_detail,
                }),
            );
            if matches!(read_failure, Some(("stream_idle_timeout", _)))
                && super::recovery::record_idle_timeout(app, &state.active_route_id, request, false)
                    .is_error()
            {
                continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                break 'rounds;
            }
            if route_recovery_poll {
                record_continuation_trace(
                    app,
                    trace_context,
                    "native_stream_continuation_recovery_poll_error",
                    json!({
                        "round": round_number,
                        "deployment_id": state.active_route_id,
                        "model": model,
                        "exception": exception_detail,
                    }),
                );
                continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                break 'rounds;
            }
            let delivered = format!("{seen_text}{round_text}");
            let resumed = continuation_resume_on_a_sibling_route(
                request,
                &delivered,
                require_visible_text,
                stream_idle_timeout_seconds,
                wire,
                &mut state,
                retry,
                app,
                trace_context,
                round_number,
                model,
                &keepalives,
                exception_detail,
                false,
            )
            .await;
            match resumed {
                Some((next, from_poll)) => {
                    route_recovery_poll = from_poll;
                    response = next;
                    continue;
                }
                None => {
                    continuation_error = Some(INCOMPLETE_STREAM_ERROR.to_owned());
                    break 'rounds;
                }
            }
        }

        if !released {
            if let Some(terminal) = final_terminal {
                record_continuation_trace(
                    app,
                    trace_context,
                    "native_stream_continuation_complete",
                    json!({
                        "round": round_number,
                        "delivered_chars": seen_text.chars().count(),
                        "rounds": round_number,
                    }),
                );
                push_continuation_frame(&keepalives, chat_sse_frame(&terminal)).await;
                if let Some(frame) =
                    chat_usage_frame(request, usage_source, &aggregated_usage, saw_usage)
                {
                    push_continuation_frame(&keepalives, frame).await;
                }
                return frames;
            }
            record_continuation_trace(
                app,
                trace_context,
                "native_stream_continuation_empty",
                json!({"round": round_number}),
            );
            continuation_error =
                Some("The continuation reached the output limit without adding text.".to_owned());
            break;
        }
        seen_text.push_str(&round_text);
        if !round_ceiling_hit {
            record_continuation_trace(
                app,
                trace_context,
                "native_stream_continuation_done",
                json!({
                    "round": round_number,
                    "delivered_chars": seen_text.chars().count(),
                    "rounds": round_number,
                }),
            );
            if let Some(terminal) = final_terminal {
                push_continuation_frame(&keepalives, chat_sse_frame(&terminal)).await;
            }
            if let Some(frame) =
                chat_usage_frame(request, usage_source, &aggregated_usage, saw_usage)
            {
                push_continuation_frame(&keepalives, frame).await;
            }
            return frames;
        }
        round_number += 1;
    }
    if continuation_error.is_none() && max_rounds > 0 {
        continuation_error = Some("Every continuation round reached the output limit.".to_owned());
    }
    if let Some(frame) = chat_usage_frame(request, usage_source, &aggregated_usage, saw_usage) {
        push_continuation_frame(&keepalives, frame).await;
    }
    if let Some(error) = continuation_error {
        let message = format!("The answer is incomplete. {error}");
        push_continuation_frame(
            &keepalives,
            super::stream::terminal(
                Wire::Chat,
                json!({"type": "server_error", "code": "upstream_stream_incomplete", "message": message}),
                None,
            )
            .to_vec(),
        )
        .await;
    }
    frames
}

pub(super) fn chat_delta_text(value: &Value) -> String {
    value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("delta"))
        .and_then(|delta| delta.get("content"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Append the synthesized trailing usage chunk for a continued Chat answer.
/// The original sums every round's usage and re-publishes it on the
/// accounting source chunk with `choices: []`.
fn chat_usage_frame(
    request: &Value,
    usage_source: &Value,
    usage: &Map<String, Value>,
    saw_usage: bool,
) -> Option<Vec<u8>> {
    if !saw_usage || !stream_options_include_usage(request) {
        return None;
    }
    let mut frame = usage_source.clone();
    let object = frame.as_object_mut()?;
    object.insert("choices".into(), json!([]));
    object.insert("usage".into(), Value::Object(usage.clone()));
    Some(chat_sse_frame(&frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_request() -> Value {
        json!({
            "model":"default-chat",
            "messages":[{"role":"user","content":"Translate this."}],
            "stream":true,
            "max_tokens":4096
        })
    }

    #[test]
    fn recognizes_chat_length_and_anthropic_ceiling_reasons() {
        assert_eq!(
            native_stream_output_limit_reason(&json!({"choices":[{"finish_reason":"length"}]})),
            Some("length".to_owned())
        );
        assert!(
            native_stream_output_limit_reason(&json!({"choices":[{"finish_reason":"stop"}]}))
                .is_none()
        );
        assert!(
            native_stream_output_limit_reason(&json!({"delta":{"stop_reason":"max_tokens"}}))
                .is_some()
        );
    }

    #[test]
    fn empty_functions_tools_and_content_match_python_truthiness() {
        let mut request = chat_request();
        request["functions"] = json!([]);
        request["tools"] = json!([]);
        assert!(request_is_continuable_native_stream(&request, Wire::Chat));

        request["messages"][0]["content"] = json!([]);
        assert!(request_is_continuable_native_stream(&request, Wire::Chat));

        request["functions"] = json!([{"name":"f"}]);
        assert!(!request_is_continuable_native_stream(&request, Wire::Chat));

        let mut messages_request = request;
        messages_request["messages"] = json!([{"role":"user","content":[]}]);
        messages_request["functions"] = json!([]);
        messages_request["tools"] = json!([]);
        assert!(request_is_continuable_native_stream(
            &messages_request,
            Wire::Messages
        ));
        messages_request["tools"] = json!([{"type":"function"}]);
        assert!(!request_is_continuable_native_stream(
            &messages_request,
            Wire::Messages
        ));
    }

    #[test]
    fn request_gate_and_continuation_payload_match_the_chat_contract() {
        let request = chat_request();
        assert!(request_is_continuable_native_stream(&request, Wire::Chat));
        let payload =
            continuation_request_payload(&request, "already translated.", false, Wire::Chat)
                .unwrap();
        assert_eq!(payload["model"], "default-chat");
        assert!(payload.get("max_tokens").is_none());
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[2]["content"], CONTINUATION_INSTRUCTION);
    }

    #[test]
    fn tool_required_and_closed_structures_are_not_continued() {
        let mut request = chat_request();
        request["tools"] = json!([{"type":"function","function":{"name":"probe"}}]);
        request["tool_choice"] = json!("required");
        assert!(!request_is_continuable_native_stream(&request, Wire::Chat));
        assert!(answer_concluded_its_structure("<ul>\n<li>x</li>\n</ul>"));
        assert!(!answer_concluded_its_structure("<ul>\n<li>x"));
        assert!(!answer_concluded_its_structure("plain text"));
    }

    #[test]
    fn a_route_ceiling_below_the_client_budget_is_continued() {
        let mut request = chat_request();
        request["max_tokens"] = json!(32000);
        assert!(stopped_at_routes_own_ceiling(&request, Some(8188)));
        let mut client_budget = chat_request();
        client_budget["max_tokens"] = json!(4096);
        assert!(!stopped_at_routes_own_ceiling(&client_budget, Some(4096)));
        let mut no_budget = chat_request();
        no_budget.as_object_mut().unwrap().remove("max_tokens");
        assert!(stopped_at_routes_own_ceiling(&no_budget, None));
    }

    #[test]
    fn an_implicit_8192_stop_needs_the_trailing_usage_window() {
        assert!(native_stream_usage_is_implicit_output_limit(
            &json!({"max_tokens": 32000}),
            Some(8192)
        ));
        assert!(native_stream_usage_is_implicit_output_limit(
            &json!({}),
            Some(8192)
        ));
        assert!(!native_stream_usage_is_implicit_output_limit(
            &json!({"max_tokens": 8192}),
            Some(8192)
        ));
        assert!(!native_stream_usage_is_implicit_output_limit(
            &json!({"max_tokens": 32000}),
            Some(8386)
        ));
    }

    #[test]
    fn stream_chunk_failure_and_idle_timeout_helpers_behave() {
        assert!(stream_chunk_failure(
            &json!({"error":{"message":"upstream overloaded","type":"server_error","code":"overloaded_error"}})
        )
        .is_some());
        assert!(
            stream_chunk_failure(&json!({"choices":[{"delta":{"content":"ordinary"}}]})).is_none()
        );
    }

    #[test]
    fn chat_delta_text_reads_only_the_first_choice_string_content() {
        assert_eq!(
            chat_delta_text(&json!({"choices":[{"delta":{"content":"abc"}}]})),
            "abc"
        );
        assert_eq!(
            chat_delta_text(
                &json!({"choices":[{"delta":{"content":"first"}},{"delta":{"content":"second"}}]})
            ),
            "first"
        );
        assert_eq!(
            chat_delta_text(
                &json!({"choices":[{"delta":{"content":[{"text":"a"},{"text":"b"}]}}]})
            ),
            ""
        );
    }

    #[test]
    fn messages_continuation_payload_keeps_anthropic_fields_and_drops_system_messages() {
        let request = json!({
            "model":"claude",
            "stream":true,
            "max_tokens":8192,
            "system":[{"type":"text","text":"be brief"}],
            "messages":[
                {"role":"system","content":"be brief"},
                {"role":"user","content":"hello"}
            ],
            "stop_sequences":["END"],
            "thinking":{"type":"enabled","budget_tokens":1024},
            "top_k":5,
            "metadata":{"user_id":"u"},
            "container":"c",
            "temperature":0.2
        });
        let payload =
            continuation_request_payload(&request, "partial answer", false, Wire::Messages)
                .unwrap();
        assert_eq!(payload["call_type"], "anthropic_messages");
        assert_eq!(payload["max_tokens"], 8192);
        assert_eq!(payload["system"], request["system"]);
        assert_eq!(payload["stop_sequences"], json!(["END"]));
        assert_eq!(payload["thinking"], request["thinking"]);
        assert_eq!(payload["top_k"], 5);
        assert_eq!(payload["metadata"], request["metadata"]);
        assert_eq!(payload["container"], "c");
        assert_eq!(payload["temperature"], 0.2);
        let roles: Vec<_> = payload["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        let mut missing_budget = request.clone();
        missing_budget.as_object_mut().unwrap().remove("max_tokens");
        assert!(
            continuation_request_payload(&missing_budget, "x", false, Wire::Messages).is_none()
        );
    }

    #[test]
    fn stream_options_only_carries_include_usage_for_chat() {
        let mut request = chat_request();
        request["stream_options"] = json!({"include_usage": true, "other": 1});
        let payload = continuation_request_payload(&request, "x", false, Wire::Chat).unwrap();
        assert_eq!(payload["stream_options"], json!({"include_usage": true}));
        request["stream_options"] = json!({"include_usage": false});
        let payload = continuation_request_payload(&request, "x", false, Wire::Chat).unwrap();
        assert!(payload.get("stream_options").is_none());
    }

    #[test]
    fn usage_output_tokens_reads_both_wire_shapes() {
        assert_eq!(
            native_stream_usage_output_tokens(&json!({"usage":{"completion_tokens":8192}})),
            Some(8192)
        );
        assert_eq!(
            native_stream_usage_output_tokens(&json!({"response":{"usage":{"output_tokens":12}}})),
            Some(12)
        );
        assert_eq!(
            native_stream_usage_output_tokens(&json!({"usage":{"output_tokens":10.5}})),
            Some(10)
        );
        assert_eq!(
            native_stream_usage_output_tokens(&json!({"usage":{"output_tokens":true}})),
            None
        );
        assert_eq!(native_stream_usage_output_tokens(&json!({})), None);
    }

    #[test]
    fn split_chat_finish_chunk_releases_the_last_delta_and_clears_usage() {
        let chunk = json!({
            "id":"resp-1",
            "choices":[{"index":0,"delta":{"content":"last"},"finish_reason":"length"}],
            "usage":{"completion_tokens":5}
        });
        let (visible, terminal) = split_chat_finish_chunk(&chunk).unwrap();
        assert_eq!(visible["choices"][0]["delta"]["content"], "last");
        assert!(visible["choices"][0]["finish_reason"].is_null());
        assert!(visible.get("usage").is_none());
        assert_eq!(terminal["choices"][0]["delta"], json!({}));
        assert_eq!(terminal["choices"][0]["finish_reason"], "length");
        assert_eq!(terminal["id"], "resp-1");
        assert!(
            split_chat_finish_chunk(&json!({"choices":[{"delta":{},"finish_reason":"stop"}]}))
                .is_none()
        );
    }

    #[test]
    fn sse_frame_ranges_returns_frames_without_separators() {
        let body = b"data: {}\n\ndata: [DONE]\n\n";
        let ranges = sse_frame_ranges(body);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&body[ranges[0].0..ranges[0].1], b"data: {}");
        assert_eq!(&body[ranges[1].0..ranges[1].1], b"data: [DONE]");
    }

    #[test]
    fn chat_token_usage_sums_integer_token_keys_and_details_recursively() {
        let mut total = Map::new();
        sum_chat_token_usage(
            &mut total,
            &json!({
                "prompt_tokens": 10,
                "completion_tokens": 20,
                "completion_tokens_details": {"reasoning_tokens": 3},
                "ignored": "text",
                "flag": true
            }),
        );
        sum_chat_token_usage(
            &mut total,
            &json!({
                "prompt_tokens": 5,
                "completion_tokens": 7,
                "completion_tokens_details": {"reasoning_tokens": 4},
                "duration": 1.5
            }),
        );
        assert_eq!(total["prompt_tokens"], 15);
        assert_eq!(total["completion_tokens"], 27);
        assert_eq!(total["completion_tokens_details"]["reasoning_tokens"], 7);
        assert!(!total.contains_key("ignored"));
        assert!(!total.contains_key("flag"));
        assert!(!total.contains_key("duration"));
    }

    #[test]
    fn selected_marker_merge_updates_only_excluded_ids_and_preserves_verified_pin() {
        let payload = json!({
            "model": "Chat",
            "messages": [{"role": "user", "content": "hi"}],
            "_excluded_deployment_ids": ["b-route"],
            "_young_router_verified_fallback_deployment_ids": ["a-route"]
        });
        let marker = json!({
            "model_info": {"id": "a-route", "model_group": "Chat"},
            "_excluded_deployment_ids": ["c-route"]
        });
        let mut updated = payload.clone();
        assert!(apply_selected_deployment_marker_to_payload(
            &mut updated,
            &marker
        ));
        assert_eq!(
            updated["_excluded_deployment_ids"],
            json!(["b-route", "c-route"])
        );
        assert_eq!(
            updated[crate::responses_request::VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY],
            json!(["a-route"])
        );
        assert!(updated.get("model_info").is_none());
        assert!(updated.get("litellm_metadata").is_none());
    }

    #[test]
    fn another_candidate_route_is_configured_requires_an_unexcluded_sibling() {
        let configured: std::collections::BTreeSet<String> =
            ["a", "b"].into_iter().map(str::to_owned).collect();
        let one_excluded: std::collections::BTreeSet<String> =
            ["a"].into_iter().map(str::to_owned).collect();
        assert!(configured_routes_leave_a_candidate(
            &configured,
            &one_excluded
        ));
        assert!(!configured_routes_leave_a_candidate(
            &configured,
            &configured
        ));
        assert!(configured_routes_leave_a_candidate(
            &std::collections::BTreeSet::new(),
            &configured
        ));
    }

    #[test]
    fn continuation_recovery_poll_respects_streaming_fallback_policy() {
        let payload = json!({
            "model": "Continue",
            "messages": [{"role":"user","content":"hi"}],
            "stream": true
        });
        assert!(continuation_poll_allowed(
            &payload,
            429,
            br#"{"error":{"message":"too many requests, rate limit"}}"#
        ));
        assert!(continuation_poll_allowed(
            &payload,
            503,
            br#"{"error":{"message":"No deployments available for selected model"}}"#
        ));
        // Parameter / terminal refusals are policy=error: never poll.
        assert!(!continuation_poll_allowed(
            &payload,
            400,
            br#"{"error":{"message":"Invalid parameter: temperature","type":"invalid_request_error"}}"#
        ));
        assert!(!continuation_poll_allowed(
            &payload,
            400,
            br#"{"error":{"message":"context_length_exceeded: maximum context length"}}"#
        ));
        // Model-not-found and body-size rejections cannot be repaired by polling.
        assert!(!continuation_poll_allowed(
            &payload,
            404,
            br#"{"error":{"message":"model_not_found: The model `x` does not exist"}}"#
        ));
        assert!(!continuation_poll_allowed(
            &payload,
            413,
            br#"{"error":{"message":"request body too large"}}"#
        ));
        // Non-streaming payload never opens a stream recovery poll.
        let mut non_stream = payload.clone();
        non_stream["stream"] = json!(false);
        assert!(!continuation_poll_allowed(
            &non_stream,
            429,
            br#"{"error":{"message":"rate limit"}}"#
        ));
    }
}
