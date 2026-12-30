//! Original streaming-error fallback payload rules from `proxy/streaming.py`.
//!
//! This module owns the request-shape gates only.  The stream layer invokes a
//! retry through its captured candidate dispatcher and records the outcome.

use crate::wire::Wire;
use serde_json::{Map, Value, json};

pub(crate) const ATTEMPT_METADATA_KEY: &str = "streaming_error_fallback_attempted";

const COMMON_KEYS: &[&str] = &[
    "model",
    "tools",
    "tool_choice",
    "temperature",
    "top_p",
    "stream_timeout",
    "stream_idle_timeout_seconds",
    "stream_start_timeout_seconds",
    "api_base",
    "api_key",
    "api_version",
    "custom_llm_provider",
    "litellm_params",
    "model_info",
    "extra_body",
    "extra_headers",
    "generationConfig",
    "_young_router_audio_refused_deployment_ids",
];

const RESPONSES_KEYS: &[&str] = &[
    "input",
    "instructions",
    "max_output_tokens",
    "truncation",
    "text",
    "include",
    "store",
    "previous_response_id",
    "client_metadata",
    "prompt_cache_key",
    "parallel_tool_calls",
    "reasoning",
    "user",
    "service_tier",
    "seed",
    "stop",
    "response_format",
    "stream_options",
];

const CHAT_KEYS: &[&str] = &[
    "messages",
    "n",
    "max_tokens",
    "max_completion_tokens",
    "parallel_tool_calls",
    "reasoning",
    "reasoning_effort",
    "user",
    "service_tier",
    "seed",
    "stop",
    "response_format",
    "stream_options",
    "functions",
    "function_call",
    "modalities",
    "audio",
];

const MESSAGES_KEYS: &[&str] = &[
    "messages",
    "max_tokens",
    "stop_sequences",
    "system",
    "thinking",
    "container",
    "top_k",
    "metadata",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FallbackMethod {
    Responses,
    Chat,
    Messages,
}

impl FallbackMethod {
    #[allow(dead_code)]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Responses => "aresponses",
            Self::Chat => "acompletion",
            Self::Messages => "anthropic_messages",
        }
    }

    fn keys(self) -> &'static [&'static str] {
        match self {
            Self::Responses => RESPONSES_KEYS,
            Self::Chat => CHAT_KEYS,
            Self::Messages => MESSAGES_KEYS,
        }
    }
}

pub(crate) fn supports(request_data: &Value) -> bool {
    request_data.get("stream").and_then(Value::as_bool) == Some(true)
        && (request_data
            .get("input")
            .is_some_and(|value| !value.is_null())
            || request_data
                .get("messages")
                .is_some_and(|value| !value.is_null()))
}

pub(crate) fn method_for(client_wire: Wire, request_data: &Value) -> Option<FallbackMethod> {
    if request_data.get("input").is_some() || client_wire == Wire::Responses {
        return Some(FallbackMethod::Responses);
    }
    if request_data.get("messages").is_some() {
        return Some(if client_wire == Wire::Messages {
            FallbackMethod::Messages
        } else {
            FallbackMethod::Chat
        });
    }
    None
}

fn metadata_attempted(request_data: &Value) -> bool {
    ["litellm_metadata", "metadata"].iter().any(|key| {
        request_data
            .get(*key)
            .and_then(Value::as_object)
            .and_then(|object| object.get(ATTEMPT_METADATA_KEY))
            == Some(&Value::Bool(true))
    })
}

pub(crate) fn already_attempted(request_data: &Value) -> bool {
    metadata_attempted(request_data)
}

/// Internal terminal reasons which the gateway has already classified as a
/// route-side streaming failure that another ordered deployment may answer.
/// These mirror the original eligibility classes reachable while an HTTP body
/// is being consumed: local stream timeouts, an incomplete stream and a body
/// read failure.  Request/policy refusals never reach this path.
pub(crate) fn is_retryable_reason(reason: &str) -> bool {
    matches!(
        reason,
        "upstream_stream_idle_timeout"
            | "upstream_request_timeout"
            | "upstream_stream_incomplete"
            | "upstream_stream_read_error"
    )
}

pub(super) fn no_deployments_available_error(text: &str) -> bool {
    text.contains("no deployments available")
        || text.contains("no healthy deployment")
        || (text.contains("available model group fallbacks=none") && text.contains("deployment"))
        || (text.contains("routerratelimiterror") && text.contains("deployment"))
}

pub(super) fn priority_deployment_failover_error(
    status: u16,
    bytes: &[u8],
    request_data: &Value,
) -> bool {
    if super::reasoning_replay::is_encrypted_replay_refused(status, bytes) {
        return true;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.contains("upstream_compaction_unsupported") {
        return true;
    }
    if matches!(status, 400 | 413)
        && text.contains("request body storage capacity exhausted")
        && super::capability_state::structured_compaction(request_data)
    {
        return true;
    }
    if super::trace_details::request_body_size_rejection(status, &text) {
        return true;
    }
    let reason = super::trace_details::trace_reason(status, bytes);
    if matches!(
        reason.as_str(),
        "terminal-prompt-or-policy"
            | "image-generation-tool-all-deployments-unsupported"
            | "context-size-refused"
            | "local-gateway-auth-rejected"
            | "responses-schema-unsupported"
            | "reasoning-effort-unsupported"
            | "thinking-tool-choice-refused"
            | "upstream-max-tokens-cap"
            | "upstream-request-body-capacity"
    ) {
        return false;
    }
    if text.contains("response payload is not completed")
        || text.contains("transferencodingerror")
        || text.contains("stream unexpectedly ended")
        || text.contains("stream ended before a terminal")
        || text.contains("connection reset by peer")
        || text.contains("connection refused")
        || text.contains("deadline exceeded")
        || text.contains("upstream request timeout")
        || text.contains("temporarily unavailable")
        || text.contains("server is overloaded")
        || text.contains("service unavailable")
    {
        return true;
    }
    matches!(
        reason.as_str(),
        "upstream-request-body-too-large"
            | "audio-input-unsupported"
            | "invalid-audio-data"
            | "upstream-model-unavailable"
            | "upstream-request-unprocessable"
            | "upstream-client-identity-required"
            | "upstream-relay-capacity"
            | "upstream-channel-refused"
            | "upstream-queued"
            | "upstream-session-rejected"
            | "upstream-account-restricted"
            | "upstream-client-version-rejected"
            | "upstream-model-unpriced"
            | "upstream-tool-history-rejected"
            | "upstream-input-modality-unsupported"
            | "upstream-request-field-rejected"
            | "upstream-auth-or-balance"
            | "upstream-gateway-bad-request"
            | "upstream-model-not-found"
            | "image-generation-tool-runtime-fallback"
            | "image-parameter-or-capability-bad-request"
            | "upstream-truncated-stream"
            | "upstream-network-connectivity"
            | "upstream-body-read-failed"
            | "model-concurrency-limit"
            | "upstream-status-404"
            | "upstream-status-408"
            | "upstream-status-429"
            | "upstream-temporary-text"
    ) || reason.starts_with("upstream-status-")
        || status >= 500
}

/// The response-body/status subset of the original
/// `_is_streaming_error_fallback_eligible` predicate.  The original test suite
/// names three top-level owners: request-scoped priority deployment failover,
/// no deployments available, and a thinking-replay contract refusal.
pub(crate) fn is_eligible_response(status: u16, bytes: &[u8], request_data: &Value) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    super::reasoning_replay::is_contract_error(status, bytes)
        || no_deployments_available_error(&text)
        || priority_deployment_failover_error(status, bytes, request_data)
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn model_info_of(request_data: &Value) -> Map<String, Value> {
    if let Some(info) = request_data.get("model_info").and_then(Value::as_object) {
        return info.clone();
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(info) = request_data
            .get(key)
            .and_then(Value::as_object)
            .and_then(|metadata| metadata.get("model_info"))
            .and_then(Value::as_object)
        {
            return info.clone();
        }
    }
    Map::new()
}

fn metadata_dict(request_data: &Value, key: &str) -> Map<String, Value> {
    request_data
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn request_model_group(request_data: &Value) -> Option<String> {
    if let Some(model) = non_empty_str(request_data.get("model")) {
        return Some(model.to_owned());
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(group) = non_empty_str(metadata_dict(request_data, key).get("model_group")) {
            return Some(group.to_owned());
        }
    }
    None
}

fn request_metadata_model_group(request_data: &Value) -> Option<String> {
    for key in ["litellm_metadata", "metadata"] {
        let metadata = metadata_dict(request_data, key);
        for model_key in [
            "responses_chat_bridge_original_model_group",
            "original_model_group",
            "model_group",
        ] {
            if let Some(group) = non_empty_str(metadata.get(model_key)) {
                return Some(group.to_owned());
            }
        }
    }
    None
}

fn selected_deployment_model_group(request_data: &Value) -> Option<String> {
    let info = model_info_of(request_data);
    for key in ["model_group", "model_name"] {
        if let Some(group) = non_empty_str(info.get(key)) {
            return Some(group.to_owned());
        }
    }
    None
}

fn route_key_part<'a>(route_key: &'a str, name: &str) -> Option<&'a str> {
    for part in route_key.split(" / ") {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case(name) && !value.trim().is_empty() {
            return Some(value.trim());
        }
    }
    None
}

fn selected_route_upstream_model(request_data: &Value) -> Option<String> {
    let info = model_info_of(request_data);
    if let Some(model) = non_empty_str(info.get("model")) {
        return Some(model.to_owned());
    }
    if let Some(params) = request_data
        .get("litellm_params")
        .and_then(Value::as_object)
        && let Some(model) = non_empty_str(params.get("model"))
    {
        return Some(model.to_owned());
    }
    let metadata_route_key = metadata_dict(request_data, "litellm_metadata")
        .get("route_key")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let route_key = non_empty_str(info.get("route_key"))
        .map(str::to_owned)
        .or(metadata_route_key)
        .unwrap_or_default();
    if route_key.is_empty() {
        return None;
    }
    if let Some(upstream) = route_key_part(&route_key, "upstream") {
        return Some(upstream.to_owned());
    }
    // Legacy `provider / model / key=...` shape: second segment has no `=`.
    let parts: Vec<&str> = route_key.split(" / ").map(str::trim).collect();
    if parts.len() >= 2 && !parts[1].is_empty() && !parts[1].contains('=') {
        return Some(parts[1].to_owned());
    }
    None
}

fn model_route_slug(model: &str) -> Option<String> {
    let text = model.trim();
    if text.is_empty() {
        return None;
    }
    let slug = text.rsplit_once('/').map_or(text, |(_, tail)| tail.trim());
    (!slug.is_empty()).then(|| slug.to_owned())
}

fn should_prefer_selected_route_model(payload_model: &str, selected_route_model: &str) -> bool {
    if payload_model.trim().is_empty() || selected_route_model.trim().is_empty() {
        return false;
    }
    if selected_route_model == payload_model {
        return false;
    }
    match (
        model_route_slug(payload_model),
        model_route_slug(selected_route_model),
    ) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    }
}

fn explicit_route_model_group(request_data: &Value) -> Option<String> {
    let info = model_info_of(request_data);
    let route_key = non_empty_str(info.get("route_key"))?;
    route_key_part(route_key, "model").map(str::to_owned)
}

fn has_deployment_route_key(request_data: &Value) -> bool {
    let info = model_info_of(request_data);
    if non_empty_str(info.get("route_key")).is_some() {
        if non_empty_str(request_data.get("api_base")).is_none()
            && non_empty_str(
                request_data
                    .get("litellm_params")
                    .and_then(|p| p.get("api_base")),
            )
            .is_none()
        {
            return true;
        }
    }
    let params = request_data
        .get("litellm_params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_context = info.get("id").is_some_and(|v| !v.is_null())
        || info
            .get("provider")
            .is_some_and(|v| !v.is_null() && v != "")
        || info
            .get("api_key_name")
            .is_some_and(|v| !v.is_null() && v != "")
        || info.get("order").is_some_and(|v| !v.is_null())
        || params.get("model").is_some_and(|v| !v.is_null())
        || params.get("api_base").is_some_and(|v| !v.is_null())
        || request_data
            .get("custom_llm_provider")
            .is_some_and(|v| !v.is_null() && v != "");
    has_context
}

fn apply_payload_model_priority(request_data: &Value, payload: &mut Map<String, Value>) {
    let litellm_metadata = metadata_dict(request_data, "litellm_metadata");
    let external_web_search_payload = litellm_metadata.get("external_web_search_continuation")
        == Some(&Value::Bool(true))
        || litellm_metadata.get("external_web_search_synthesis") == Some(&Value::Bool(true));
    let selected_route_upstream = selected_route_upstream_model(request_data);
    let request_group = request_model_group(request_data);
    let selected_group = selected_deployment_model_group(request_data);
    let original_group = request_metadata_model_group(request_data);
    let payload_model = non_empty_str(payload.get("model")).map(str::to_owned);

    if external_web_search_payload {
        let model_group = selected_group
            .or(original_group)
            .or(request_group)
            .or(payload_model);
        if let Some(model_group) = model_group {
            payload.insert("model".into(), Value::String(model_group));
        }
    } else if payload_model.is_none() {
        if let Some(request_group) = request_group {
            payload.insert("model".into(), Value::String(request_group));
        }
    } else if let (Some(payload_model), Some(selected_upstream)) =
        (payload_model, selected_route_upstream)
        && selected_upstream != payload_model
        && selected_group.as_deref() != Some(payload_model.as_str())
        && should_prefer_selected_route_model(&payload_model, &selected_upstream)
        && (litellm_metadata
            .get("responses_chat_bridge_original_model_group")
            .and_then(Value::as_str)
            == Some(payload_model.as_str())
            || has_deployment_route_key(request_data))
        && explicit_route_model_group(request_data).as_deref() != Some(payload_model.as_str())
    {
        payload.insert("model".into(), Value::String(selected_upstream));
    }
}

/// Build the replay payload accepted by one streaming-error fallback round.
/// Returns None for the same original shape gates (missing model or wire
/// payload, and an inherited one-shot attempt marker unless allowed).
pub(crate) fn build_payload(
    request_data: &Value,
    client_wire: Wire,
    allow_repeated_attempt: bool,
) -> Option<Value> {
    if !allow_repeated_attempt && metadata_attempted(request_data) {
        return None;
    }
    let method = method_for(client_wire, request_data)?;
    let mut payload = Map::new();
    for key in COMMON_KEYS.iter().chain(method.keys()) {
        let Some(value) = request_data.get(*key) else {
            continue;
        };
        if !value.is_null() {
            payload.insert((*key).to_owned(), value.clone());
        }
    }
    if method != FallbackMethod::Messages && !payload.contains_key("service_tier") {
        if let Some(service_tier) =
            super::codex_fast_tier::injected_request_service_tier(request_data)
        {
            payload.insert("service_tier".into(), Value::String(service_tier));
        }
    }
    apply_payload_model_priority(request_data, &mut payload);
    if payload
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(|model| model.trim().is_empty())
    {
        return None;
    }
    match method {
        FallbackMethod::Responses if !payload.contains_key("input") => return None,
        FallbackMethod::Chat | FallbackMethod::Messages if !payload.contains_key("messages") => {
            return None;
        }
        FallbackMethod::Messages if !payload.contains_key("max_tokens") => return None,
        _ => {}
    }

    let mut metadata = request_data
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(top) = request_data.get("metadata").and_then(Value::as_object) {
        if method == FallbackMethod::Messages {
            payload.insert("metadata".into(), Value::Object(top.clone()));
        }
        for (key, value) in top {
            metadata.insert(key.clone(), value.clone());
        }
    }
    for key in ["request_id", "litellm_call_id", "call_id"] {
        if let Some(value) = request_data.get(key).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                metadata
                    .entry(key.to_owned())
                    .or_insert_with(|| Value::String(value.to_owned()));
            }
        }
    }
    metadata.insert(ATTEMPT_METADATA_KEY.into(), Value::Bool(true));
    payload.insert("litellm_metadata".into(), Value::Object(metadata));
    payload.insert("stream".into(), Value::Bool(true));
    Some(Value::Object(payload))
}

#[allow(dead_code)]
pub(crate) fn trace_fields(method: FallbackMethod, payload: &Value) -> Value {
    json!({
        "method": method.name(),
        "target_order": payload.get("_target_order").cloned().unwrap_or(Value::Null),
        "excluded_deployment_ids": payload.get("_excluded_deployment_ids").cloned().unwrap_or_else(|| json!([])),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn support_is_only_streaming_with_a_wire_payload() {
        assert!(supports(&json!({"stream":true,"input":"hi"})));
        assert!(supports(&json!({"stream":true,"messages":[]})));
        assert!(!supports(&json!({"stream":false,"input":"hi"})));
        assert!(!supports(&json!({"stream":true})));
    }

    #[test]
    fn method_matches_the_client_wire() {
        assert_eq!(
            method_for(Wire::Responses, &json!({"input":"hi"})),
            Some(FallbackMethod::Responses)
        );
        assert_eq!(
            method_for(Wire::Chat, &json!({"messages":[]})),
            Some(FallbackMethod::Chat)
        );
        assert_eq!(
            method_for(Wire::Messages, &json!({"messages":[]})),
            Some(FallbackMethod::Messages)
        );
    }

    #[test]
    fn payload_copies_the_original_allowlist_and_marks_the_attempt() {
        let request = json!({
            "model":"Public",
            "input":"hello",
            "stream":true,
            "instructions":"be brief",
            "temperature":0.2,
            "unknown_field":"drop me",
            "metadata":{"trace":"m"},
            "request_id":"req-1"
        });
        let payload = build_payload(&request, Wire::Responses, false).unwrap();
        assert_eq!(payload["model"], "Public");
        assert_eq!(payload["input"], "hello");
        assert_eq!(payload["instructions"], "be brief");
        assert_eq!(payload["temperature"], 0.2);
        assert!(payload.get("unknown_field").is_none());
        assert_eq!(payload["litellm_metadata"][ATTEMPT_METADATA_KEY], true);
        assert_eq!(payload["litellm_metadata"]["request_id"], "req-1");
        assert_eq!(payload["stream"], true);
        assert!(build_payload(&payload, Wire::Responses, false).is_none());
        assert!(build_payload(&payload, Wire::Responses, true).is_some());
    }

    #[test]
    fn payload_requires_the_original_method_fields() {
        assert!(
            build_payload(&json!({"model":"M","stream":true}), Wire::Responses, false).is_none()
        );
        assert!(
            build_payload(
                &json!({"model":"M","messages":[],"stream":true}),
                Wire::Messages,
                false
            )
            .is_none()
        );
        assert!(
            build_payload(
                &json!({"model":"","input":"x","stream":true}),
                Wire::Responses,
                false
            )
            .is_none()
        );
    }

    #[test]
    fn only_route_side_stream_failures_are_retryable() {
        for reason in [
            "upstream_stream_idle_timeout",
            "upstream_request_timeout",
            "upstream_stream_incomplete",
            "upstream_stream_read_error",
        ] {
            assert!(is_retryable_reason(reason));
        }
        for reason in ["content_policy", "invalid_request", "upstream_status_400"] {
            assert!(!is_retryable_reason(reason));
        }
    }

    #[test]
    fn response_eligibility_names_the_three_original_owners() {
        let request = json!({"model":"Public","input":"hello","stream":true});
        assert!(is_eligible_response(
            400,
            br#"{"error":{"message":"The reasoning_text in the thinking mode must be passed back to the API"}}"#,
            &request
        ));
        assert!(is_eligible_response(
            400,
            br#"{"error":{"message":"No deployments available"}}"#,
            &request
        ));
        assert!(is_eligible_response(
            400,
            br#"{"error":{"message":"Encrypted function output content could not be decrypted or decoded."}}"#,
            &request
        ));
        assert!(is_eligible_response(
            400,
            b"response payload is not completed: <transferencodingerror: 400>",
            &request
        ));
        assert!(!is_eligible_response(
            400,
            br#"{"error":{"message":"maximum context length exceeded"}}"#,
            &request
        ));
        assert!(!is_eligible_response(
            400,
            br#"{"error":{"message":"unknown input field"}}"#,
            &request
        ));
    }

    #[test]
    fn priority_failover_covers_route_owned_errors_after_the_wording_classifier() {
        let request = json!({"model":"Public","input":"hello","stream":true});
        for message in [
            r#"{"error":{"message":"Model demo has not been priced by the administrator yet"}}"#,
            r#"{"error":{"message":"account has been suspended"}}"#,
            r#"{"error":{"message":"extra_body: extra inputs are not permitted"}}"#,
            r#"{"error":{"message":"403 forbidden: upstream access forbidden"}}"#,
        ] {
            assert!(
                is_eligible_response(400, message.as_bytes(), &request),
                "{message}"
            );
        }
        for message in [
            r#"{"error":{"message":"invalid requested reasoning effort"}}"#,
            r#"{"error":{"message":"content policy violation"}}"#,
            r#"{"error":{"message":"tool_choice is not supported in thinking mode"}}"#,
        ] {
            assert!(
                !is_eligible_response(400, message.as_bytes(), &request),
                "{message}"
            );
        }
    }

    #[test]
    fn priority_failover_includes_transport_body_failures() {
        let request = json!({"model":"Public","input":"hello","stream":true});
        for message in [
            "peer closed connection without sending complete message body",
            "error sending request: connection reset",
            "chunked encoding error while reading body",
        ] {
            assert!(
                is_eligible_response(502, message.as_bytes(), &request),
                "{message}"
            );
        }
    }

    #[test]
    fn fallback_payload_model_priority_matches_original_cases() {
        let build = |req: Value| build_payload(&req, Wire::Responses, true);

        // 1. Prefers selected route over outer alias (original bridge metadata).
        let p = build(json!({
            "call_type":"aresponses","model":"legacy-chat","input":"Original request","stream":true,
            "litellm_metadata":{"responses_chat_bridge_original_model_group":"legacy-chat"},
            "model_info":{"id":"79f0dc70","route_key":"provider_chat / openai/vendor-chat / key=default / order=1"}
        })).unwrap();
        assert_eq!(p["model"], "openai/vendor-chat");
        assert_eq!(
            p["model_info"]["route_key"],
            "provider_chat / openai/vendor-chat / key=default / order=1"
        );

        // 2. Reads new route_key upstream=.
        let p = build(json!({
            "call_type":"aresponses","model":"legacy-chat","input":"Original request","stream":true,
            "model_info":{"id":"79f0dc70","route_key":"model=llmwebsearch / provider=provider_chat / upstream=openai/vendor-chat / host=chat-provider.example / key=default / order=1"}
        })).unwrap();
        assert_eq!(p["model"], "openai/vendor-chat");

        // 3. Keeps explicit route model group (`model=logical-chat`).
        let p = build(json!({
            "call_type":"aresponses","model":"logical-chat","input":"Original request","stream":true,
            "model_info":{"id":"failed-primary","route_key":"model=logical-chat / provider=primary / upstream=openai/primary-chat / order=1"}
        })).unwrap();
        assert_eq!(p["model"], "logical-chat");

        // 4. Does not infer group from upstream-only litellm_params? Original test asserts upstream wins here.
        let p = build(json!({
            "call_type":"aresponses","model":"logical-chat","input":"Original request","stream":true,
            "litellm_params":{"model":"openai/primary-chat"},
            "model_info":{"id":"failed-primary"}
        })).unwrap();
        assert_eq!(p["model"], "openai/primary-chat", "{p}");

        // 5. Preserves selected runtime credentials.
        let p = build(json!({
            "call_type":"aresponses","model":"openai/vendor-chat","input":"Original request","stream":true,
            "api_base":"https://chat-provider.example/v1","api_key":"sk-test-route","custom_llm_provider":"openai",
            "model_info":{"id":"79f0dc70","route_key":"provider_chat / openai/vendor-chat / key=default / order=1"}
        })).unwrap();
        assert_eq!(p["api_base"], "https://chat-provider.example/v1");
        assert_eq!(p["api_key"], "sk-test-route");
        assert_eq!(p["custom_llm_provider"], "openai");

        // 6. Uses selected route without original metadata.
        let p = build(json!({
            "call_type":"aresponses","model":"legacy-chat","input":"Original request","stream":true,
            "model_info":{"id":"79f0dc70","route_key":"provider_chat / openai/vendor-chat / key=default / order=1"}
        })).unwrap();
        assert_eq!(p["model"], "openai/vendor-chat");

        // 7. Keeps plain provider-wrapped model group (same slug default-chat).
        let p = build(json!({
            "call_type":"aresponses","model":"default-chat","input":"Original request","stream":true,
            "model_info":{"id":"route-large","route_key":"compat_provider / openai/default-chat / key=x-pro / order=3"}
        })).unwrap();
        assert_eq!(p["model"], "default-chat");

        // external_web_search payload prefers selected deployment model_group.
        let p = build(json!({
            "call_type":"aresponses","model":"openai/vendor-chat","input":"hi","stream":true,
            "litellm_metadata":{"external_web_search_continuation":true,"model_group":"fallback-group"},
            "model_info":{"id":"x","model_group":"selected-group"}
        })).unwrap();
        assert_eq!(p["model"], "selected-group");
    }
}
