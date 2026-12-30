//! Shared route-trace detail builders for the gateway paths that mirror the
//! original's exception and request summaries.

use crate::{config::Route, runtime::Runtime, wire::Wire};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

fn surface_word(wire: Wire) -> &'static str {
    match wire {
        Wire::Chat => "chat",
        Wire::Responses => "responses",
        Wire::Messages => "messages",
        Wire::Images => "image_generation",
    }
}

fn wire_surface(wire: Wire) -> Option<&'static str> {
    match wire {
        Wire::Chat => Some("openai/chat"),
        Wire::Responses => Some("openai/responses"),
        Wire::Messages => Some("anthropic"),
        Wire::Images => None,
    }
}

pub(super) fn deployment(route: &Route, wire: Option<Wire>) -> Value {
    let mut value = super::capability_state::trace_deployment(route);
    if let Some(wire) = wire
        && let Some(surface) = wire_surface(wire)
        && let Some(object) = value.as_object_mut()
    {
        object.insert("surface".into(), json!(surface));
    }
    value
}

pub(super) fn deployment_list(routes: &[&Route]) -> Vec<Value> {
    routes.iter().map(|route| deployment(route, None)).collect()
}

pub(super) fn request_has_image_input(body: &Value) -> bool {
    super::image_inputs::request_has_image_input(body)
}

fn clean_text(value: &str, limit: usize) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

/// Use the first queue delay in the upstream envelope, including escaped JSON.
pub(super) fn retry_after_seconds(text: &str) -> Option<f64> {
    static WAIT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let captures = WAIT
        .get_or_init(|| {
            regex::Regex::new(
                r#"(?i)retry[_\-\s]?after(?:[_\-\s]?seconds)?\\*"?\s*[:=]?\s*\\*"?(\d+(?:\.\d+)?)"#,
            )
            .unwrap()
        })
        .captures(text)?;
    let seconds = captures[1].parse::<f64>().ok()?;
    (seconds > 0.0 && seconds.is_finite()).then_some(seconds)
}

fn contains_any(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

pub(super) fn context_size_error(text: &str) -> bool {
    if text.contains("max_output_tokens")
        && !contains_any(
            text,
            &[
                "max_input_tokens",
                "input tokens",
                "prompt tokens",
                "context length",
                "context window",
                "maximum context",
            ],
        )
    {
        return false;
    }
    contains_any(
        text,
        &[
            "maximum context length",
            "context length exceeded",
            "context window exceeded",
            "exceeds the context window",
            "exceeded context window",
            "context length limit",
            "context window limit",
            "prompt is too long",
            "prompt too long",
            "input is too long",
            "input too long",
            "too many input tokens",
            "too many prompt tokens",
            "reduce the length of the input",
            "reduce your input",
            "tokens exceeds the model",
            "tokens exceed the model",
            "context_length_exceeded",
            "context_window_exceeded",
            "max_context_length_exceeded",
            "超出模型长度上限",
            "精简对话",
        ],
    )
}

pub(super) fn request_body_size_rejection(status: u16, text: &str) -> bool {
    if status == 413 {
        return true;
    }
    status == 400
        && contains_any(
            text,
            &[
                "内容过长",
                "请求体过大",
                "请求过大",
                "报文过长",
                "内容过大",
                "request body too large",
                "request body is too large",
                "request entity too large",
                "payload too large",
                "body too large",
                "body is too large",
                "content too long",
                "content is too long",
                "request too large",
            ],
        )
}

fn configured_policy(
    configured: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: &'static str,
) -> &'static str {
    match configured(key)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "error" => "error",
        "recovery" => "recovery",
        "recovery_cooldown" => "recovery_cooldown",
        _ => default,
    }
}

fn recovery_policy_with(
    status: u16,
    bytes: &[u8],
    configured: impl Fn(&str) -> Option<String>,
) -> &'static str {
    recovery_policy_with_retry_after(status, bytes, configured, None)
}

pub(super) fn recovery_policy_with_retry_after(
    status: u16,
    bytes: &[u8],
    configured: impl Fn(&str) -> Option<String>,
    retry_after: Option<f64>,
) -> &'static str {
    let raw = String::from_utf8_lossy(bytes);
    let lower = raw.to_ascii_lowercase();
    let reason = super::trace_classifier::trace_reason(status, bytes);
    if super::reasoning_replay::is_contract_error(status, bytes) {
        return "recovery";
    }
    match reason.as_str() {
        "audio-input-unsupported"
        | "image-generation-tool-all-deployments-unsupported"
        | "thinking-tool-choice-refused"
        | "local-gateway-auth-rejected" => return "error",
        "reasoning-effort-unsupported" => {
            return configured_policy(
                &configured,
                "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR",
                "error",
            );
        }
        "model-concurrency-limit"
        | "upstream-channel-refused"
        | "upstream-queued"
        | "no-available-deployment"
        | "upstream-client-identity-required"
        | "upstream-tool-history-rejected"
        | "upstream-input-modality-unsupported"
        | "upstream-request-field-rejected" => return "recovery",
        _ => {}
    }
    if status == 402 || super::trace_classifier::balance_error(&lower) {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_BALANCE",
            "recovery_cooldown",
        );
    }
    if matches!(
        reason.as_str(),
        "upstream-relay-capacity" | "upstream-model-unavailable"
    ) {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_SERVER",
            "recovery_cooldown",
        );
    }
    if status == 403 {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR",
            "recovery_cooldown",
        );
    }
    if matches!(
        reason.as_str(),
        "terminal-prompt-or-policy"
            | "context-size-refused"
            | "upstream-request-body-too-large"
            | "responses-schema-unsupported"
            | "upstream-gateway-bad-request"
            | "image-parameter-or-capability-bad-request"
            | "upstream-compatible-bad-request"
            | "upstream-max-tokens-cap"
            | "invalid-audio-data"
            | "encrypted-replay-refused"
    ) || super::trace_classifier::ssl_verification_error(&lower)
    {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR",
            "error",
        );
    }
    if matches!(
        reason.as_str(),
        "upstream-session-rejected"
            | "upstream-account-restricted"
            | "upstream-client-version-rejected"
            | "upstream-model-unpriced"
    ) {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR",
            "recovery_cooldown",
        );
    }
    // Some relays wrap a transient capacity answer in HTTP 400. Its wording
    // must be considered before the generic client-error policy.
    if matches!(status, 400 | 409 | 422) && reason != "upstream-temporary-text" {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR",
            "error",
        );
    }
    if reason == "upstream-network-connectivity" {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_NETWORK",
            "recovery",
        );
    }
    if matches!(
        reason.as_str(),
        "upstream-truncated-stream"
            | "upstream-body-read-failed"
            | "upstream-request-body-capacity"
    ) || (status != 429 && super::trace_classifier::upstream_http_route_error(status, &lower))
    {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_SERVER",
            "recovery_cooldown",
        );
    }
    if status == 429 || reason == "upstream-temporary-text" {
        let policy = configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_RATE_LIMIT",
            "recovery_cooldown",
        );
        if policy == "recovery" {
            let horizon = configured("YOUNG_ROUTER_QUOTA_RESET_COOLDOWN_HORIZON_SECONDS")
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite())
                .map(|value| value.max(0.0))
                .unwrap_or(60.0);
            if super::recovery::is_quota_window_rate_limit(status, &lower, horizon, retry_after) {
                return "recovery_cooldown";
            }
        }
        return policy;
    }
    if super::trace_classifier::upstream_temporary_text(&lower) {
        return configured_policy(
            &configured,
            "YOUNG_ROUTER_RECOVERY_POLICY_RATE_LIMIT",
            "recovery_cooldown",
        );
    }
    configured_policy(
        &configured,
        "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR",
        "error",
    )
}

/// The original `_recovery_policy_for_exception` reads both the status and the
/// wording before falling back to the request-error policy.  This captures the
/// reachable HTTP-response branches shared by gateway call sites that do not
/// carry a runtime-settings handle.
pub(super) fn recovery_policy(status: u16, bytes: &[u8]) -> &'static str {
    recovery_policy_with(status, bytes, |key| std::env::var(key).ok())
}

/// Settings-aware form for request handling, where persisted runtime settings
/// may differ from the process environment.
pub(super) fn recovery_policy_for(
    status: u16,
    bytes: &[u8],
    settings: &crate::runtime::Runtime,
) -> &'static str {
    recovery_policy_with(status, bytes, |key| settings.explicit_get(key))
}

pub(super) const IMAGE_GENERATION_TOOL_ALL_DEPLOYMENTS_UNSUPPORTED_REASON: &str =
    "image-generation-tool-all-deployments-unsupported";
pub(super) const IMAGE_GENERATION_TOOL_RUNTIME_FALLBACK_REASON: &str =
    "image-generation-tool-runtime-fallback";

pub(super) fn image_parameter_or_capability_bad_request(lower: &str) -> bool {
    const IMAGE_MARKERS: &[&str] = &[
        "image",
        "images/",
        "image_generation",
        "gpt-image",
        "dall-e",
        "output_format",
        "output format",
        "output_compression",
        "invalid size",
        "unsupported size",
        "size must",
        "invalid quality",
        "unsupported quality",
        "invalid dimensions",
        "unsupported dimensions",
        "invalid aspect ratio",
        "unsupported aspect ratio",
    ];
    const CAPABILITY_MARKERS: &[&str] = &[
        "unsupported tool",
        "unsupported tool type",
        "unsupported_tool",
        "tool not supported",
        "tool is not supported",
        "tool unsupported",
        "unknown tool",
        "invalid tool",
        "invalid tool type",
        "image_generation tool",
        "image generation tool",
        "image_generation_tool",
        "image generation is not available",
        "image_generation is not available",
        "image_generation not available",
        "invalid model name",
        "model not found",
        "requires an image model",
        "unsupported model",
        "not support",
        "not supported",
        "unsupported",
        "unknown parameter",
        "unrecognized parameter",
        "unsupported parameter",
        "unsupported value",
        "invalid parameter",
        "invalid_request_error",
        "bad_response_status_code",
        "invalid size",
        "unsupported size",
        "size must",
        "invalid quality",
        "unsupported quality",
        "invalid output_format",
        "unsupported output_format",
        "invalid output format",
        "unsupported output format",
        "invalid dimensions",
        "unsupported dimensions",
        "invalid aspect ratio",
        "unsupported aspect ratio",
        "expected one of",
        "must be one of",
        "should be one of",
        "valid values",
        "allowed values",
    ];
    contains_any(lower, IMAGE_MARKERS) && contains_any(lower, CAPABILITY_MARKERS)
}

/// The reachable HTTP-response subset of the original `_trace_exception`
/// reason classifier.
pub(super) fn trace_reason(status: u16, bytes: &[u8]) -> String {
    super::trace_classifier::trace_reason(status, bytes)
}

/// The original `_trace_exception` fields that a route can supply without
/// reconstructing a Python exception object.
pub(super) fn exception(route: &Route, wire: Wire, status: u16, bytes: &[u8]) -> Value {
    exception_with_policy(route, wire, status, bytes, recovery_policy(status, bytes))
}

pub(super) fn exception_for(
    route: &Route,
    wire: Wire,
    status: u16,
    bytes: &[u8],
    settings: &crate::runtime::Runtime,
    retry_after: Option<f64>,
) -> Value {
    let policy = recovery_policy_with_retry_after(
        status,
        bytes,
        |key| settings.explicit_get(key),
        retry_after,
    );
    exception_with_policy(route, wire, status, bytes, policy)
}

fn exception_with_policy(
    route: &Route,
    wire: Wire,
    status: u16,
    bytes: &[u8],
    policy: &str,
) -> Value {
    let mut value = super::reasoning_replay::trace_exception(status, bytes);
    let Some(object) = value.as_object_mut() else {
        return value;
    };
    object.insert("failed_deployment_id".into(), json!(route.id));
    object.insert(
        "failed_deployment_route_key".into(),
        route
            .info
            .get("route_key")
            .and_then(Value::as_str)
            .map_or(Value::Null, |value| json!(value)),
    );
    object.insert("failed_deployment_order".into(), json!(route.order));
    object.insert(
        "failed_deployment_surface".into(),
        wire_surface(wire).map_or(Value::Null, |value| json!(value)),
    );
    object.insert("recovery_policy".into(), json!(policy));
    if let Some(seconds) = retry_after_seconds(&String::from_utf8_lossy(bytes)) {
        object.insert("retry_after_seconds".into(), json!(seconds));
    }
    value
}

/// `_trace_exception` for a synthesized exception whose reason is carried by an
/// attribute: the original `_image_generation_tool_runtime_fallback_exception`
/// is a bare `RuntimeError("image_generation runtime fallback")`.
pub(super) fn image_generation_runtime_fallback_exception(route: &Route, wire: Wire) -> Value {
    image_generation_runtime_fallback_exception_parts(
        &route.id,
        route.info.get("route_key").unwrap_or(&Value::Null),
        route.order,
        wire,
    )
}

pub(super) fn image_generation_runtime_fallback_exception_parts(
    route_id: &str,
    route_key: &Value,
    route_order: f64,
    wire: Wire,
) -> Value {
    json!({
        "class": "RuntimeError",
        "status_code": Value::Null,
        "reason": IMAGE_GENERATION_TOOL_RUNTIME_FALLBACK_REASON,
        "text": "image_generation runtime fallback",
        "failed_deployment_id": route_id,
        "failed_deployment_route_key": route_key,
        "failed_deployment_order": route_order,
        "failed_deployment_surface": wire_surface(wire).map_or(Value::Null, |value| json!(value)),
        "recovery_policy": "error",
    })
}

/// Replace the reason of an `exception()` summary, for the attribute-based
/// reasons (`image-generation-tool-all-deployments-unsupported`) that the raw
/// status/body pair cannot name on its own.
pub(super) fn exception_with_reason(
    route: &Route,
    wire: Wire,
    status: u16,
    bytes: &[u8],
    reason: &str,
) -> Value {
    let mut value = exception(route, wire, status, bytes);
    if let Some(object) = value.as_object_mut() {
        object.insert("reason".into(), json!(reason));
    }
    value
}

pub(super) fn image_generation_all_deployments_unsupported_exception_parts(
    route_id: &str,
    route_key: &Value,
    route_order: f64,
    wire: Wire,
    message: &str,
) -> Value {
    json!({
        "class": "BadRequestError",
        "status_code": 400,
        "reason": IMAGE_GENERATION_TOOL_ALL_DEPLOYMENTS_UNSUPPORTED_REASON,
        "text": message.chars().take(320).collect::<String>(),
        "failed_deployment_id": route_id,
        "failed_deployment_route_key": route_key,
        "failed_deployment_order": route_order,
        "failed_deployment_surface": wire_surface(wire).map_or(Value::Null, |value| json!(value)),
        "recovery_policy": "error",
    })
}

const INTERNAL_CONTEXT_PREFIXES: [&str; 11] = [
    "another language model started to solve this problem",
    "<codex_internal_context",
    "<environment_context>",
    "<permissions instructions>",
    "<app-context>",
    "<collaboration_mode>",
    "<skills_instructions>",
    "<plugins_instructions>",
    "<skill>",
    "<subagent_notification>",
    "<send_user_message_question_reply>",
];

fn is_internal_context(text: &str) -> bool {
    let lowered = text.trim_start().to_lowercase();
    INTERNAL_CONTEXT_PREFIXES
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
}

fn content_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = clean_text(text, usize::MAX);
            (!text.is_empty()).then_some(text)
        }
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.as_str()),
                    Value::Object(object) => object
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| object.get("content").and_then(Value::as_str)),
                    _ => None,
                })
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let parts = clean_text(&parts, usize::MAX);
            (!parts.is_empty()).then_some(parts)
        }
        Value::Object(object) => object
            .get("text")
            .and_then(Value::as_str)
            .map(|text| clean_text(text, usize::MAX))
            .filter(|text| !text.is_empty()),
        _ => None,
    }
}

pub(crate) fn latest_user_block(source: &Value) -> Option<(String, bool)> {
    user_preview(source, 2000)
}

fn user_preview(source: &Value, limit: usize) -> Option<(String, bool)> {
    match source {
        Value::String(text) => {
            let cleaned = clean_text(text, usize::MAX);
            if cleaned.is_empty() || is_internal_context(&cleaned) {
                None
            } else {
                let truncated = cleaned.chars().count() > limit;
                Some((cleaned.chars().take(limit).collect(), truncated))
            }
        }
        Value::Array(items) => items.iter().rev().take(40).find_map(|item| {
            let object = item.as_object()?;
            let role = object.get("role").and_then(Value::as_str)?;
            if !role.eq_ignore_ascii_case("user") && !role.eq_ignore_ascii_case("human") {
                return None;
            }
            let text = object
                .get("content")
                .and_then(content_text)
                .or_else(|| object.get("text").and_then(content_text))?;
            if is_internal_context(&text) {
                return None;
            }
            let truncated = text.chars().count() > limit;
            Some((text.chars().take(limit).collect(), truncated))
        }),
        _ => None,
    }
}

fn internal_context_block_count(source: &Value) -> usize {
    let Some(items) = source.as_array() else {
        return if source.as_str().is_some_and(is_internal_context) {
            1
        } else {
            0
        };
    };
    items
        .iter()
        .rev()
        .take(40)
        .filter(|item| {
            item.get("content")
                .and_then(content_text)
                .or_else(|| item.get("text").and_then(content_text))
                .is_some_and(|text| is_internal_context(&text))
        })
        .count()
}

fn effective_tools(body: &Value) -> (Vec<Value>, Vec<Value>) {
    let top_level = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut additional = Vec::new();
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("additional_tools")
                && let Some(tools) = item.get("tools").and_then(Value::as_array)
            {
                additional.extend(tools.iter().cloned());
            }
        }
    }
    (top_level, additional)
}

pub(super) fn trace_tool_summary(body: &Value) -> Value {
    let (top_level, additional) = effective_tools(body);
    let mut effective = top_level.clone();
    effective.extend(additional.iter().cloned());
    let effective_value = Value::Array(effective.clone());
    let mut origins = Vec::new();
    if !top_level.is_empty() {
        origins.push("top_level");
    }
    if !additional.is_empty() {
        origins.push("additional_tools");
    }
    json!({
        "count": effective.len(),
        "top_level_count": top_level.len(),
        "additional_tools_count": additional.len(),
        "origins": origins,
        "types": crate::responses_bridge::trace_tool_types(&effective_value),
        "names": crate::responses_bridge::trace_tool_names(&effective_value),
        "exposed": trace_exposed_tools(&effective_value),
        "tool_choice": body.get("tool_choice").cloned().unwrap_or(Value::Null),
        "parallel_tool_calls": body.get("parallel_tool_calls").cloned().unwrap_or(Value::Null),
        "has_web_search_tool": effective.iter().any(|tool| {
            tool.get("type").and_then(Value::as_str).is_some_and(|kind| {
                matches!(kind, "web_search" | "web_search_preview" | "openrouter:web_search" | "openrouter.web_search" | "openrouter_web_search")
            })
        }),
        "has_image_generation_tool": effective.iter().any(|tool| {
            tool.get("type").and_then(Value::as_str) == Some("image_generation")
        }),
        "has_image_input": request_has_image_input(body),
        "has_web_search_options": body.get("web_search_options").is_some(),
    })
}

fn trace_exposed_tools(tools: &Value) -> Vec<Value> {
    fn visit(tool: &Value, inherited_namespace: Option<&str>, depth: usize, out: &mut Vec<Value>) {
        if depth > 2 || out.len() >= 40 {
            return;
        }
        let Some(object) = tool.as_object() else {
            return;
        };
        let function = object.get("function").and_then(Value::as_object);
        let name = function
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .or_else(|| object.get("name").and_then(Value::as_str));
        let namespace = object
            .get("x-young-router-responses-namespace")
            .or_else(|| object.get("namespace"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::trim)
            .or(inherited_namespace);
        let mut item = Map::new();
        item.insert(
            "type".into(),
            object.get("type").cloned().unwrap_or(Value::Null),
        );
        item.insert(
            "name".into(),
            name.map_or(Value::Null, |value| json!(value)),
        );
        if let Some(namespace) = namespace {
            item.insert("namespace".into(), json!(namespace));
        }
        out.push(Value::Object(item));
        let child_namespace = if object.get("type").and_then(Value::as_str) == Some("namespace")
            && name.is_some_and(|value| !value.trim().is_empty())
        {
            name.map(str::trim)
        } else {
            namespace
        };
        if let Some(children) = object.get("tools").and_then(Value::as_array) {
            for child in children.iter().take(40) {
                visit(child, child_namespace, depth + 1, out);
                if out.len() >= 40 {
                    break;
                }
            }
        }
    }
    let mut out = Vec::new();
    if let Some(items) = tools.as_array() {
        for tool in items.iter().take(40) {
            visit(tool, None, 0, &mut out);
            if out.len() >= 40 {
                break;
            }
        }
    }
    out
}

fn python_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) => {
            if number.is_i64() || number.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn trace_count_label(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "<missing>".to_owned(),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                "<empty>".to_owned()
            } else {
                text.to_owned()
            }
        }
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        Some(value) => value.to_string(),
    }
}

fn add_trace_count(counts: &mut BTreeMap<String, u64>, value: Option<&Value>) {
    *counts.entry(trace_count_label(value)).or_default() += 1;
}

fn image_reference_string(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text),
        Value::Object(object) => object
            .get("url")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty()),
        _ => None,
    }
}

fn trace_text_length(value: &Value, inline_image_lengths: &mut Vec<usize>, depth: usize) -> usize {
    if value.is_null() || depth > 8 {
        return 0;
    }
    match value {
        Value::String(text) => text.chars().count(),
        Value::Array(items) => items
            .iter()
            .map(|item| trace_text_length(item, inline_image_lengths, depth + 1))
            .sum(),
        Value::Object(object) => {
            let mut media_key = None;
            if let Some(image_url) = object.get("image_url").and_then(image_reference_string)
                && image_url.starts_with("data:image/")
                && let Some(position) = image_url.find(";base64,")
            {
                media_key = Some("image_url");
                inline_image_lengths.push(image_url[position + 8..].chars().count());
            } else if object.get("type").and_then(Value::as_str) == Some("image")
                && let Some(source) = object.get("source").and_then(Value::as_object)
                && source.get("type").and_then(Value::as_str) == Some("base64")
                && let Some(data) = source.get("data").and_then(Value::as_str)
                && !data.is_empty()
            {
                media_key = Some("source");
                inline_image_lengths.push(data.chars().count());
            }
            object
                .iter()
                .filter(|(key, _)| media_key != Some(key.as_str()))
                .map(|(_, item)| trace_text_length(item, inline_image_lengths, depth + 1))
                .sum()
        }
        _ => 0,
    }
}

fn trace_content_part_types(value: &Value) -> Vec<String> {
    let Some(parts) = value.as_array() else {
        return Vec::new();
    };
    let mut types = Vec::new();
    for part in parts.iter().take(40) {
        let part_type = match part {
            Value::Object(object) => object
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            Value::String(_) => Some("text".to_owned()),
            other => Some(python_type_name(other).to_owned()),
        };
        if let Some(part_type) = part_type
            && !types.contains(&part_type)
        {
            types.push(part_type);
        }
    }
    types
}

fn trace_block_history(sample: &mut Map<String, Value>, parts: &[Value]) {
    // The tail preview can miss early cache marks in a single-message transcript.
    let mut marks = Vec::new();
    let mut tail = Vec::with_capacity(6);
    let mut prefix_chars = 0;
    let mut largest_len = 0;
    let mut largest_index = 0;
    for (index, block) in parts.iter().enumerate() {
        let len = block
            .get("text")
            .and_then(Value::as_str)
            .map_or(0, |text| text.chars().count());
        prefix_chars += len;
        if len > largest_len {
            largest_len = len;
            largest_index = index;
        }
        if parts.len() - index <= 6 {
            tail.push(len);
        }
        if marks.len() < 4 && block.get("cache_control").is_some_and(|v| !v.is_null()) {
            marks.push(json!({"index": index, "prefix_chars": prefix_chars}));
        }
    }
    sample.insert("part_count".into(), json!(parts.len()));
    sample.insert("cache_breakpoints".into(), Value::Array(marks));
    sample.insert("tail_text_lengths".into(), json!(tail));
    sample.insert("largest_text_index".into(), json!(largest_index));
}

fn trace_tool_call_item_exists(item: &Value) -> bool {
    const TYPES: [&str; 8] = [
        "function",
        "function_call",
        "custom_tool_call",
        "tool_call",
        "tool_search_call",
        "web_search_call",
        "image_generation_call",
        "computer_call",
    ];
    let Some(object) = item.as_object() else {
        return false;
    };
    let item_type = object.get("type").and_then(Value::as_str);
    let function = object.get("function").and_then(Value::as_object);
    let has_identity = ["id", "call_id"]
        .iter()
        .any(|key| object.get(*key).is_some_and(|value| !value.is_null()));
    if item_type == Some("function") && function.is_some() && !has_identity {
        return false;
    }
    if item_type.is_none_or(|kind| !TYPES.contains(&kind)) {
        let named = function
            .and_then(|value| value.get("name"))
            .is_some_and(|value| match value {
                Value::Null | Value::Bool(false) => false,
                Value::String(text) => !text.is_empty(),
                Value::Number(number) => number.as_f64() != Some(0.0),
                Value::Array(items) => !items.is_empty(),
                Value::Object(items) => !items.is_empty(),
                Value::Bool(true) => true,
            });
        if !named || !has_identity {
            return false;
        }
    }
    true
}

fn input_shape(source: &Value) -> Value {
    let Some(items) = source.as_array() else {
        return json!({"kind": if source.is_null() { Value::Null } else { json!(python_type_name(source)) }});
    };
    let mut top_type_counts = BTreeMap::<String, u64>::new();
    let mut role_counts = BTreeMap::<String, u64>::new();
    let mut content_type_counts = BTreeMap::<String, u64>::new();
    let mut part_type_counts = BTreeMap::<String, u64>::new();
    let mut status_counts = BTreeMap::<String, u64>::new();
    let mut text_lengths = Vec::<usize>::new();
    let mut inline_image_lengths = Vec::<usize>::new();
    let mut sample_items = Vec::<Value>::new();
    let mut tool_output_count = 0usize;
    let mut tool_call_count = 0usize;

    for (index, item) in items.iter().enumerate() {
        if let Some(object) = item.as_object() {
            let item_type = object.get("type");
            let role = object.get("role");
            let content = object.get("content");
            let status = object.get("status");
            let content_kind = content
                .filter(|value| !value.is_null())
                .map(python_type_name);
            let content_text_len = content
                .map(|value| trace_text_length(value, &mut inline_image_lengths, 0))
                .unwrap_or(0);
            let tool_output_text_len = if item_type.and_then(Value::as_str).is_some_and(|kind| {
                matches!(
                    kind,
                    "function_call_output" | "custom_tool_call_output" | "computer_call_output"
                )
            }) {
                object
                    .get("output")
                    .map(|value| trace_text_length(value, &mut inline_image_lengths, 0))
                    .unwrap_or(0)
            } else {
                0
            };
            let is_tool_call = trace_tool_call_item_exists(item);
            let tool_call_input_text_len = if is_tool_call {
                object
                    .get("input")
                    .map(|value| trace_text_length(value, &mut inline_image_lengths, 0))
                    .unwrap_or(0)
                    + object
                        .get("arguments")
                        .map(|value| trace_text_length(value, &mut inline_image_lengths, 0))
                        .unwrap_or(0)
            } else {
                0
            };
            let text_len = content_text_len + tool_output_text_len + tool_call_input_text_len;
            add_trace_count(&mut top_type_counts, item_type);
            if role.is_some_and(|value| !value.is_null()) {
                add_trace_count(&mut role_counts, role);
            }
            if let Some(kind) = content_kind {
                *content_type_counts.entry(kind.to_owned()).or_default() += 1;
            }
            if let Some(content) = content {
                for part_type in trace_content_part_types(content) {
                    *part_type_counts.entry(part_type).or_default() += 1;
                }
            }
            if let Some(status) = status.and_then(Value::as_str) {
                *status_counts
                    .entry(trace_count_label(Some(&Value::String(status.to_owned()))))
                    .or_default() += 1;
            }
            if item_type.and_then(Value::as_str).is_some_and(|kind| {
                matches!(
                    kind,
                    "function_call_output"
                        | "custom_tool_call_output"
                        | "computer_call_output"
                        | "tool_output"
                        | "tool_result"
                )
            }) || role.and_then(Value::as_str) == Some("tool")
            {
                tool_output_count += 1;
            }
            if is_tool_call {
                tool_call_count += 1;
            }
            if let Some(nested) = object.get("tool_calls").and_then(Value::as_array) {
                for nested_call in nested {
                    if trace_tool_call_item_exists(nested_call) {
                        tool_call_count += 1;
                    }
                }
            }
            if text_len > 0 {
                text_lengths.push(text_len);
            }
            if index < 8 || index >= items.len().saturating_sub(8).max(8) {
                let part_types = content.map(trace_content_part_types).unwrap_or_default();
                let mut sample = Map::new();
                sample.insert("index".into(), json!(index));
                sample.insert("type".into(), item_type.cloned().unwrap_or(Value::Null));
                sample.insert("role".into(), role.cloned().unwrap_or(Value::Null));
                sample.insert(
                    "content_kind".into(),
                    content_kind.map_or(Value::Null, |value| json!(value)),
                );
                sample.insert("text_len".into(), json!(text_len));
                if !part_types.is_empty() {
                    sample.insert("part_types".into(), json!(part_types));
                }
                if items.len() == 1
                    && let Some(parts) = content.and_then(Value::as_array)
                    && parts.len() > 20
                {
                    trace_block_history(&mut sample, parts);
                }
                if let Some(status) = status.and_then(Value::as_str) {
                    sample.insert("status".into(), json!(status));
                }
                if tool_output_text_len > 0 {
                    sample.insert("tool_output_text_len".into(), json!(tool_output_text_len));
                }
                if tool_call_input_text_len > 0 {
                    sample.insert(
                        "tool_call_input_text_len".into(),
                        json!(tool_call_input_text_len),
                    );
                }
                sample_items.push(Value::Object(sample));
            }
        } else {
            add_trace_count(
                &mut top_type_counts,
                Some(&Value::String(python_type_name(item).to_owned())),
            );
            let text_len = trace_text_length(item, &mut inline_image_lengths, 0);
            if text_len > 0 {
                text_lengths.push(text_len);
            }
            if index < 8 || index >= items.len().saturating_sub(8).max(8) {
                sample_items.push(json!({
                    "index": index,
                    "type": python_type_name(item),
                    "text_len": text_len,
                }));
            }
        }
    }

    let mut sorted_lengths = text_lengths.clone();
    sorted_lengths.sort_unstable();
    let total_text_len: usize = text_lengths.iter().sum();
    let longest_text_len = sorted_lengths.last().copied().unwrap_or(0);
    let p95_text_len = if sorted_lengths.is_empty() {
        0
    } else {
        let position = ((sorted_lengths.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(sorted_lengths.len() - 1);
        sorted_lengths[position]
    };
    json!({
        "kind": "list",
        "item_count": items.len(),
        "top_type_counts": top_type_counts,
        "role_counts": role_counts,
        "content_type_counts": content_type_counts,
        "content_part_type_counts": part_type_counts,
        "status_counts": status_counts,
        "tool_call_count": tool_call_count,
        "tool_output_count": tool_output_count,
        "total_text_len": total_text_len,
        "longest_text_len": longest_text_len,
        "p95_text_len": p95_text_len,
        "inline_image_count": inline_image_lengths.len(),
        "inline_image_base64_chars": inline_image_lengths.iter().sum::<usize>(),
        "sample_items": sample_items,
        "sample_truncated_middle": items.len() > sample_items.len(),
    })
}

fn generation_summary(body: &Value) -> Value {
    let mut result = Map::new();
    for key in [
        "temperature",
        "top_p",
        "max_output_tokens",
        "max_tokens",
        "max_completion_tokens",
        "parallel_tool_calls",
        "response_format",
        "service_tier",
        "truncation",
        "seed",
    ] {
        if let Some(value) = body.get(key)
            && !value.is_null()
        {
            result.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(result)
}

fn trace_metadata_flags(body: &Value) -> Value {
    const KEYS: [&str; 26] = [
        "responses_tool_adapter_attempted",
        "responses_tool_adapter_preemptive",
        "responses_chat_bridge_attempted",
        "responses_chat_bridge_preemptive",
        "responses_context_truncation_fallback_attempted",
        "litellm_image_generation_streaming_fallback_attempted",
        "streaming_error_fallback_attempted",
        "stream_idle_timeout_triggered",
        "stream_start_timeout_triggered",
        "xhigh_reasoning_compat_retry_attempted",
        "codex_descendant_cleanup",
        "codex_compaction_optimized",
        "codex_compaction_max_output_tokens",
        "external_web_search_synthesis",
        "external_web_search_continuation",
        "responses_tool_adapter_preemptive_reason",
        "responses_tool_adapter_fallback_reason",
        "responses_native_client_tool_passthrough",
        "responses_chat_bridge_fallback_reason",
        "responses_chat_bridge_preemptive_reason",
        "web_search_provider_declined",
        "responses_function_tool_schema_compat_retry",
        "dsh_vision_router_attempted",
        "codex_fast_default_service_tier",
        "codex_chat_tool_loop_recovery",
        "young_router_output_token_cap_retry",
    ];
    let mut flags = Map::new();
    for container in ["litellm_metadata", "metadata"] {
        let Some(metadata) = body.get(container).and_then(Value::as_object) else {
            continue;
        };
        for key in KEYS {
            if let Some(value) = metadata.get(key) {
                let limited = match value {
                    Value::String(text) => Value::String(text.chars().take(160).collect()),
                    other => other.clone(),
                };
                flags.insert(key.to_owned(), limited);
            }
        }
    }
    Value::Object(flags)
}

fn request_metadata_positive_float(body: &Value, key: &str) -> Option<f64> {
    for container in ["litellm_metadata", "metadata"] {
        let value = body.get(container).and_then(|value| value.get(key));
        let number = value.and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        });
        if let Some(number) = number
            && number.is_finite()
            && number > 0.0
        {
            return Some(number);
        }
    }
    None
}

fn request_timeouts(settings: &Runtime, body: &Value) -> Value {
    let stream_start_seconds = super::stream::Timers::new(settings, body, true)
        .start_limit()
        .map_or(0.0, |duration| duration.as_secs_f64());
    let recovery_max_seconds = request_metadata_positive_float(body, "route_recovery_max_seconds")
        .or_else(|| {
            settings
                .get("YOUNG_ROUTER_RECOVERY_MAX_SECONDS")
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
        })
        .unwrap_or(14_400.0);
    json!({
        "stream_start_seconds": stream_start_seconds,
        "recovery_max_seconds": recovery_max_seconds,
    })
}

fn gemini_stream_path(path: &str) -> bool {
    path.rsplit_once(':')
        .is_some_and(|(_, action)| action == "streamGenerateContent")
}

pub(super) fn gemini_call_type(path: &str) -> &'static str {
    if gemini_stream_path(path) {
        "agenerate_content_stream"
    } else {
        "agenerate_content"
    }
}

pub(super) fn gemini_streamed(body: &Value, path: &str) -> bool {
    gemini_stream_path(path) || body.get("stream").and_then(Value::as_bool) == Some(true)
}

/// Explicit original-wire context for a Google generateContent request.  The
/// gateway dispatches those requests through a synthetic Chat body, so route
/// trace metadata cannot be recovered from the adapted body alone.
#[derive(Clone, Debug)]
pub(super) struct GeminiTraceRequest {
    body: Value,
    path: String,
    model: Option<String>,
}

impl GeminiTraceRequest {
    pub(super) fn new(body: &Value, path: &str, model: Option<&str>) -> Self {
        Self {
            body: body.clone(),
            path: path.to_owned(),
            model: model.map(str::to_owned),
        }
    }

    pub(super) fn call_type(&self) -> &'static str {
        gemini_call_type(&self.path)
    }

    pub(super) fn streamed(&self) -> bool {
        gemini_streamed(&self.body, &self.path)
    }
}

/// A bounded request summary for gateway route traces.  The high-value
/// fields match the original `_trace_request_summary` envelope and its
/// preview/tool summaries; wider host-specific metadata is omitted.
pub(super) fn request_summary(
    body: &Value,
    route: &Route,
    client_wire: Wire,
    wire: Wire,
    settings: &Runtime,
) -> Value {
    request_summary_with_origin(body, route, client_wire, wire, settings, None)
}

/// Build a route-trace request summary with an optional explicit Gemini
/// origin.  Non-Gemini callers keep the original adapted-body inference.
pub(super) fn request_summary_with_origin(
    body: &Value,
    route: &Route,
    client_wire: Wire,
    wire: Wire,
    settings: &Runtime,
    origin: Option<&GeminiTraceRequest>,
) -> Value {
    let body = origin.map_or(body, |origin| &origin.body);
    let source = if body.get("input").is_some() {
        "input"
    } else if body.get("messages").is_some() {
        "messages"
    } else {
        "unknown"
    };
    let source_value = if source == "input" {
        body.get("input").unwrap_or(&Value::Null)
    } else if source == "messages" {
        body.get("messages").unwrap_or(&Value::Null)
    } else {
        &Value::Null
    };
    let preview_limit = settings.trace_preview_limit();
    let (latest_user, latest_user_truncated) =
        user_preview(source_value, preview_limit).unwrap_or_default();
    let tools = trace_tool_summary(body);
    let tool_types = tools["types"].clone();
    let internal_context_block_count = internal_context_block_count(source_value);
    let api_base_host = reqwest::Url::parse(&route.base)
        .ok()
        .and_then(|value| value.host_str().map(str::to_owned))
        .unwrap_or_default();
    let requested_endpoint = if origin.is_some() {
        Value::Null
    } else {
        json!(match client_wire {
            Wire::Responses => "/v1/responses",
            Wire::Chat => "/v1/chat/completions",
            Wire::Messages => "/v1/messages",
            Wire::Images => "/v1/images/generations",
        })
    };
    let model = if let Some(origin) = origin {
        origin
            .model
            .as_deref()
            .map(Value::from)
            .or_else(|| body.get("model").cloned())
            .unwrap_or_else(|| json!(route.name))
    } else {
        body.get("model").cloned().unwrap_or(Value::Null)
    };
    let model_group = origin
        .and_then(|origin| origin.model.as_deref())
        .map(Value::from)
        .or_else(|| body.get("model").cloned())
        .unwrap_or_else(|| json!(route.name));
    let stream = origin.map_or_else(
        || body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        |origin| origin.streamed(),
    );
    let mut interface = Map::new();
    interface.insert(
        "client_surface".into(),
        json!(if origin.is_some() {
            "responses"
        } else {
            surface_word(client_wire)
        }),
    );
    interface.insert(
        "effective_upstream_surface".into(),
        json!(surface_word(wire)),
    );
    interface.insert("requested_endpoint".into(), requested_endpoint);
    if let Some(origin) = origin {
        interface.insert("call_type".into(), json!(origin.call_type()));
    }
    interface.insert("stream".into(), json!(stream));
    interface.insert(
        "is_responses_api".into(),
        json!(origin.is_none() && client_wire == Wire::Responses),
    );
    interface.insert(
        "use_chat_completions_api".into(),
        json!(
            body.get("use_chat_completions_api")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    interface.insert("api_base_host".into(), json!(api_base_host));
    interface.insert(
        "upstream_url_surface".into(),
        route
            .info
            .get("upstream_url_surface")
            .cloned()
            .unwrap_or(Value::Null),
    );
    interface.insert(
        "upstream_protocol_mode".into(),
        route
            .info
            .get("upstream_protocol_mode")
            .cloned()
            .unwrap_or_else(|| json!("fallback")),
    );
    for key in [
        "supports_responses_image_input",
        "supports_responses_hosted_tools",
        "supports_responses_client_tools",
        "supports_responses_web_search",
        "supports_web_search",
    ] {
        interface.insert(
            key.into(),
            route.info.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    let mut excluded_deployment_ids: Vec<String> =
        crate::responses_request::request_excluded_deployment_ids(Some(body))
            .into_iter()
            .collect();
    excluded_deployment_ids.sort();
    let summary = json!({
        "model": model,
        "model_group": model_group,
        "deployment_id": route.id,
        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
        "target_order": route.order,
        "excluded_deployment_ids": excluded_deployment_ids,
        "preview": {
            "source": source,
            "latest_user": latest_user,
            "latest_user_kind": if latest_user.is_empty() { Value::Null } else { json!("user_request") },
            "latest_user_truncated": latest_user_truncated,
            "preview": latest_user,
            "preview_truncated": latest_user_truncated,
            "preview_limit": preview_limit,
            "scan_direction": if source_value.is_array() { json!("tail") } else { Value::Null },
            "scan_item_limit": if source_value.is_array() { json!(40) } else { Value::Null },
            "text_block_count": if source_value.is_array() { source_value.as_array().unwrap().len() } else { 0 },
            "internal_context_block_count": internal_context_block_count,
            "message_count": if source_value.is_array() { json!(source_value.as_array().unwrap().len()) } else { Value::Null },
            "tool_types": tool_types,
            "tool_choice": body.get("tool_choice").cloned().unwrap_or(Value::Null),
        },
        "input_shape": input_shape(source_value),
        "interface": Value::Object(interface),
        "reasoning": {
            "present": body.get("reasoning").is_some() || body.get("reasoning_effort").is_some(),
            "effort": body.get("reasoning").and_then(|value| value.get("effort")).cloned().unwrap_or(Value::Null),
            "reasoning": body.get("reasoning").cloned().unwrap_or(Value::Null),
            "reasoning_effort": body.get("reasoning_effort").cloned().unwrap_or(Value::Null),
            "text_verbosity": body.get("text").and_then(|value| value.get("verbosity")).cloned().unwrap_or(Value::Null),
        },
        "generation": generation_summary(body),
        "timeouts": request_timeouts(settings, body),
        "tools": tools,
        "metadata_flags": trace_metadata_flags(body),
    });
    super::image_inputs::attach_image_budget(summary, body)
}

fn trace_tool_call_name(item: &Value, item_type: &str) -> Value {
    let function = item.get("function");
    for candidate in [
        item.get("name"),
        function.and_then(|value| value.get("name")),
        item.get("tool_name"),
    ] {
        if let Some(name) = candidate.and_then(Value::as_str).map(str::trim)
            && !name.is_empty()
        {
            return json!(clean_text(name, 160));
        }
    }
    match item_type {
        "web_search_call" => json!("web_search"),
        "image_generation_call" => json!("image_generation"),
        "computer_call" => json!("computer"),
        _ => Value::Null,
    }
}

fn trace_tool_call_arguments(item: &Value) -> Value {
    let mut value = None;
    for key in ["arguments", "input", "parameters"] {
        if let Some(found) = item.get(key).filter(|value| !value.is_null()) {
            value = Some(found);
            break;
        }
    }
    if value.is_none() {
        value = item
            .get("function")
            .and_then(|function| function.get("arguments"))
            .filter(|value| !value.is_null());
    }
    match value {
        Some(Value::String(text)) => {
            let stripped = text.trim();
            if stripped.is_empty() {
                Value::String(String::new())
            } else {
                serde_json::from_str(stripped)
                    .unwrap_or_else(|_| Value::String(stripped.to_owned()))
            }
        }
        Some(value) => value.clone(),
        None => Value::Null,
    }
}

fn limited_trace_value(value: &Value, limit: usize, depth: usize) -> Value {
    if value.is_null() || value.is_boolean() || value.is_number() {
        return value.clone();
    }
    if let Some(text) = value.as_str() {
        return json!(clean_text(text, limit));
    }
    if depth >= 4 {
        return json!(clean_text(&value.to_string(), limit));
    }
    match value {
        Value::Array(items) => {
            let mut limited = items
                .iter()
                .take(20)
                .map(|item| limited_trace_value(item, limit, depth + 1))
                .collect::<Vec<_>>();
            if items.len() > 20 {
                limited.push(json!({"_truncated": true}));
            }
            Value::Array(limited)
        }
        Value::Object(object) => {
            let mut limited = Map::new();
            for (index, (key, item)) in object.iter().enumerate() {
                if index >= 30 {
                    limited.insert("_truncated".into(), json!(true));
                    break;
                }
                limited.insert(key.clone(), limited_trace_value(item, limit, depth + 1));
            }
            Value::Object(limited)
        }
        _ => Value::String(clean_text(&value.to_string(), limit)),
    }
}

fn trace_tool_call_item(item: &Value) -> Option<Value> {
    let object = item.as_object()?;
    let function = object.get("function").and_then(Value::as_object);
    let mut item_type = object.get("type").and_then(Value::as_str);
    if item_type == Some("function") && function.is_some() {
        let chat_call = ["id", "call_id"]
            .iter()
            .any(|key| object.get(*key).is_some_and(|value| !value.is_null()));
        if !chat_call {
            return None;
        }
    }
    const TYPES: [&str; 8] = [
        "function",
        "function_call",
        "custom_tool_call",
        "tool_call",
        "tool_search_call",
        "web_search_call",
        "image_generation_call",
        "computer_call",
    ];
    if item_type.is_none_or(|kind| !TYPES.contains(&kind)) {
        let named = function
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|name| !name.trim().is_empty());
        let identified = ["id", "call_id"]
            .iter()
            .any(|key| object.get(*key).is_some_and(|value| !value.is_null()));
        if !named || !identified {
            return None;
        }
        item_type = Some("function");
    }
    let item_type = item_type.unwrap_or("function");
    let mut call = Map::new();
    call.insert("type".into(), json!(item_type));
    call.insert("name".into(), trace_tool_call_name(item, item_type));
    for key in ["id", "call_id", "tool_call_id"] {
        if let Some(value) = object.get(key).and_then(Value::as_str).map(str::trim)
            && !value.is_empty()
        {
            call.insert(key.into(), json!(clean_text(value, 160)));
        }
    }
    for key in ["status", "namespace"] {
        if let Some(value) = object.get(key).and_then(Value::as_str).map(str::trim)
            && !value.is_empty()
        {
            call.insert(key.into(), json!(value));
        }
    }
    let arguments = trace_tool_call_arguments(item);
    if let Some(arguments_object) = arguments.as_object() {
        let keys = arguments_object
            .keys()
            .filter(|key| !key.trim().is_empty())
            .take(20)
            .map(|key| clean_text(key, 80))
            .collect::<Vec<_>>();
        if !keys.is_empty() {
            call.insert("argument_keys".into(), json!(keys));
        }
        let mut ranges = Map::new();
        for (key, value) in arguments_object {
            let lowered = key.to_ascii_lowercase();
            if !["line", "offset", "limit", "start", "end", "count", "length"]
                .iter()
                .any(|marker| lowered.contains(marker))
            {
                continue;
            }
            let number = match value {
                Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => continue,
                Value::Number(number) => number.as_f64(),
                _ => None,
            };
            if number.is_some_and(f64::is_finite) {
                ranges.insert(clean_text(key, 80), value.clone());
            }
        }
        if !ranges.is_empty() {
            call.insert("numeric_ranges".into(), Value::Object(ranges));
        }
    }
    if !arguments.is_null()
        && arguments.as_str() != Some("")
        && arguments.as_array().is_none_or(|items| !items.is_empty())
        && arguments.as_object().is_none_or(|items| !items.is_empty())
    {
        call.insert(
            "arguments_preview".into(),
            limited_trace_value(&arguments, 260, 0),
        );
    }
    if let Some(action) = object.get("action").and_then(Value::as_object) {
        let mut summary = Map::new();
        if let Some(kind) = action.get("type").and_then(Value::as_str).map(str::trim)
            && !kind.is_empty()
        {
            summary.insert("type".into(), json!(kind));
        }
        for key in ["query", "url"] {
            if let Some(value) = action.get(key).and_then(Value::as_str).map(str::trim)
                && !value.is_empty()
            {
                summary.insert(key.into(), json!(clean_text(value, 240)));
            }
        }
        if !summary.is_empty() {
            call.insert("action".into(), Value::Object(summary));
        }
    }
    Some(Value::Object(call))
}

pub(super) fn trace_tool_call_summary(response: &Value) -> Value {
    let mut calls = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut truncated = false;
    fn add(
        calls: &mut Vec<Value>,
        seen: &mut std::collections::HashSet<String>,
        truncated: &mut bool,
        item: &Value,
    ) {
        let Some(call) = trace_tool_call_item(item) else {
            return;
        };
        let key = serde_json::to_string(&call).unwrap_or_default();
        if !seen.insert(key) {
            return;
        }
        if calls.len() >= 20 {
            *truncated = true;
            return;
        }
        calls.push(call);
    }
    fn visit_message(
        message: &Value,
        depth: usize,
        calls: &mut Vec<Value>,
        seen: &mut std::collections::HashSet<String>,
        truncated: &mut bool,
    ) {
        if depth > 8 || !message.is_object() {
            return;
        }
        if let Some(items) = message.get("tool_calls").and_then(Value::as_array) {
            for item in items {
                add(calls, seen, truncated, item);
            }
        }
        if let Some(function) = message
            .get("function_call")
            .filter(|value| value.is_object())
        {
            let mut call = function.as_object().cloned().unwrap_or_default();
            call.insert("type".into(), json!("function_call"));
            add(calls, seen, truncated, &Value::Object(call));
        }
    }
    fn visit(
        item: &Value,
        depth: usize,
        calls: &mut Vec<Value>,
        seen: &mut std::collections::HashSet<String>,
        truncated: &mut bool,
    ) {
        if item.is_null() || depth > 8 {
            return;
        }
        if let Some(items) = item.as_array() {
            for child in items {
                visit(child, depth + 1, calls, seen, truncated);
            }
            return;
        }
        let Some(object) = item.as_object() else {
            return;
        };
        add(calls, seen, truncated, item);
        if let Some(nested) = object.get("item") {
            add(calls, seen, truncated, nested);
            visit(nested, depth + 1, calls, seen, truncated);
        }
        if let Some(output) = object.get("output").filter(|value| value.is_array()) {
            visit(output, depth + 1, calls, seen, truncated);
        }
        if let Some(response) = object.get("response").filter(|value| value.is_object()) {
            visit(response, depth + 1, calls, seen, truncated);
        }
        if let Some(choices) = object.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let Some(choice) = choice.as_object() else {
                    continue;
                };
                if let Some(message) = choice.get("message") {
                    visit_message(message, depth + 1, calls, seen, truncated);
                }
                if let Some(delta) = choice.get("delta") {
                    visit_message(delta, depth + 1, calls, seen, truncated);
                }
            }
        }
        if let Some(message) = object.get("message") {
            visit_message(message, depth + 1, calls, seen, truncated);
        }
        if let Some(items) = object.get("tool_calls").and_then(Value::as_array) {
            for item in items {
                add(calls, seen, truncated, item);
            }
        }
        if let Some(function) = object
            .get("function_call")
            .filter(|value| value.is_object())
        {
            let mut call = function.as_object().cloned().unwrap_or_default();
            call.insert("type".into(), json!("function_call"));
            add(calls, seen, truncated, &Value::Object(call));
        }
    }
    visit(response, 0, &mut calls, &mut seen, &mut truncated);
    let mut types = Vec::<String>::new();
    let mut names = Vec::<String>::new();
    for call in &calls {
        if let Some(kind) = call.get("type").and_then(Value::as_str)
            && !types.iter().any(|seen| seen == kind)
        {
            types.push(kind.to_owned());
        }
        if let Some(name) = call.get("name").and_then(Value::as_str)
            && !name.is_empty()
            && !names.iter().any(|seen| seen == name)
        {
            names.push(name.to_owned());
        }
    }
    json!({
        "count": calls.len(),
        "types": types,
        "names": names,
        "calls": calls,
        "truncated": truncated,
    })
}

pub(super) fn trace_response_summary(response: &Value) -> Value {
    json!({"tool_calls": trace_tool_call_summary(response)})
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        GeminiTraceRequest, input_shape, internal_context_block_count, latest_user_block,
        request_has_image_input, request_summary_with_origin, trace_tool_call_summary,
        trace_tool_summary,
    };
    use super::{recovery_policy, recovery_policy_with, retry_after_seconds, trace_reason};
    use crate::{config::Route, runtime::Runtime, wire::Wire};

    fn trace_route() -> Route {
        Route {
            id: "route-gemini".into(),
            name: "ResolvedModel".into(),
            stored_model: "openai/upstream-model".into(),
            custom_provider: "openai".into(),
            upstream: "upstream-model".into(),
            gate_model: "upstream-model".into(),
            base: "http://127.0.0.1:9/v1".into(),
            managed_provider: None,
            key: String::new(),
            order: 0.,
            retry_order: Some(0.),
            context: None,
            info: json!({"route_key": "route:gemini"}),
            model_mode: None,
            wire: Wire::Chat,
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
    fn request_trace_includes_sorted_exclusions_and_optional_image_budget() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        let route = trace_route();
        let summarize = |body: &Value| {
            super::request_summary(body, &route, Wire::Responses, Wire::Chat, &settings)
        };
        let mut body = json!({
            "litellm_metadata": {"excluded_deployment_ids": ["z", "a", "a", 7]},
            "input": [{"type": "input_image", "image_url": "data:image/png;base64,YWJj"}]
        });
        let summary = summarize(&body);
        assert_eq!(summary["excluded_deployment_ids"], json!(["a", "z"]));
        assert_eq!(summary["image_budget"]["image_count"], 1);
        assert_eq!(summary["image_budget"]["inline_image_bytes"], 3);
        body["_excluded_deployment_ids"] = json!([]);
        body["input"] = json!("hello");
        let summary = summarize(&body);
        assert_eq!(summary["excluded_deployment_ids"], json!([]));
        assert!(summary.get("image_budget").is_none());
    }

    #[test]
    fn gemini_request_trace_uses_the_original_wire_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Runtime::open(directory.path()).unwrap();
        let route = trace_route();
        let raw = json!({
            "model": "BodyModel",
            "contents": [{"role": "user", "parts": [{"text": "draw"}]}],
            "tools": [{"function_declarations": [{"name": "lookup", "parameters": {}}]}]
        });
        let adapted = json!({
            "model": "ResolvedModel",
            "messages": [{"role": "user", "content": "draw"}],
            "stream": true
        });
        let summary = request_summary_with_origin(
            &adapted,
            &route,
            Wire::Chat,
            Wire::Chat,
            &settings,
            Some(&GeminiTraceRequest::new(
                &raw,
                "/v1beta/models/PathModel:generateContent",
                Some("ResolvedModel"),
            )),
        );

        assert_eq!(summary["model"], "ResolvedModel");
        assert_eq!(summary["model_group"], "ResolvedModel");
        assert_eq!(summary["preview"]["source"], "unknown");
        assert_eq!(summary["preview"]["latest_user"], "");
        assert_eq!(summary["preview"]["preview"], "");
        assert_eq!(summary["preview"]["tool_types"], json!([]));
        assert_eq!(summary["tools"]["count"], 1);
        assert_eq!(summary["tools"]["top_level_count"], 1);
        assert_eq!(summary["tools"]["additional_tools_count"], 0);
        assert_eq!(summary["tools"]["origins"], json!(["top_level"]));
        assert_eq!(summary["tools"]["types"], json!([]));
        assert_eq!(summary["tools"]["names"], json!([]));
        assert_eq!(summary["interface"]["client_surface"], "responses");
        assert_eq!(summary["interface"]["effective_upstream_surface"], "chat");
        assert_eq!(summary["interface"]["requested_endpoint"], Value::Null);
        assert_eq!(summary["interface"]["call_type"], "agenerate_content");
        assert_eq!(summary["interface"]["stream"], false);
        assert_eq!(summary["interface"]["is_responses_api"], false);

        let streaming = request_summary_with_origin(
            &adapted,
            &route,
            Wire::Chat,
            Wire::Chat,
            &settings,
            Some(&GeminiTraceRequest::new(
                &raw,
                "/models/ResolvedModel:streamGenerateContent",
                Some("ResolvedModel"),
            )),
        );
        assert_eq!(
            streaming["interface"]["call_type"],
            "agenerate_content_stream"
        );
        assert_eq!(streaming["interface"]["stream"], true);
    }

    #[test]
    fn response_tool_call_summary_matches_responses_and_chat_shapes() {
        let summary = trace_tool_call_summary(&json!({
            "output": [
                {
                    "type": "function_call",
                    "name": "read_file",
                    "call_id": "call_read",
                    "arguments": "{\"path\":\"/private/a.js\",\"line_start\":20,\"line_end\":48,\"limit\":29}"
                },
                {"type": "web_search_call", "id": "ws_1", "action": {"type": "search", "query": "weather"}}
            ],
            "choices": [{"message": {"tool_calls": [{
                "id": "chat_call",
                "type": "function",
                "function": {"name": "lookup_order", "arguments": "{\"id\":\"A1\"}"}
            }]}}]
        }));
        assert_eq!(summary["count"], 3);
        assert_eq!(
            summary["calls"][0]["argument_keys"],
            json!(["path", "line_start", "line_end", "limit"])
        );
        assert_eq!(
            summary["calls"][0]["numeric_ranges"],
            json!({"line_start": 20, "line_end": 48, "limit": 29})
        );
        assert!(
            summary["names"]
                .as_array()
                .unwrap()
                .contains(&json!("read_file"))
        );
        assert!(
            summary["names"]
                .as_array()
                .unwrap()
                .contains(&json!("lookup_order"))
        );
        assert!(
            summary["types"]
                .as_array()
                .unwrap()
                .contains(&json!("web_search_call"))
        );
    }

    #[test]
    fn retry_after_parses_common_upstream_spellings() {
        assert_eq!(
            retry_after_seconds("please retry after 30 seconds"),
            Some(30.0)
        );
        assert_eq!(
            retry_after_seconds("{\"retryAfterSeconds\":12.5}"),
            Some(12.5)
        );
        assert_eq!(retry_after_seconds("retry_after_seconds: 7"), Some(7.0));
        assert_eq!(
            retry_after_seconds(r#"{\"retry-after-seconds\":\"12.5\"}"#),
            Some(12.5)
        );
        assert_eq!(
            retry_after_seconds("retry after 5; retryAfterSeconds=7"),
            Some(5.0)
        );
        assert_eq!(
            retry_after_seconds("retry after 0; retryAfterSeconds=7"),
            None
        );
        assert_eq!(retry_after_seconds("no wait"), None);
    }

    #[test]
    fn recovery_policy_matches_successful_status_and_wording_boundaries() {
        for status in [400, 409, 413, 422] {
            assert_eq!(recovery_policy(status, b"some error"), "error");
        }
        for status in [404, 429, 500, 503] {
            assert_eq!(recovery_policy(status, b"some error"), "recovery_cooldown");
        }
        assert_eq!(recovery_policy(400, b"context_length_exceeded"), "error");
        assert_eq!(recovery_policy(400, b"request body too large"), "error");
        assert_eq!(recovery_policy(429, b"rate limit"), "recovery_cooldown");
        assert_eq!(
            recovery_policy(
                400,
                b"the reasoning_text in the thinking mode must be passed back to the api."
            ),
            "recovery"
        );
        for message in [
            "Model demo has not been priced by the administrator yet",
            "account has been suspended",
            "http 403 forbidden: invalid_api_key",
            "Claude Code 2.1.63 does not support this model; version 2.1.280 or newer is required",
            "the requested model is currently unavailable",
            "no available channel",
        ] {
            assert_eq!(
                recovery_policy(400, message.as_bytes()),
                "recovery_cooldown",
                "{message}"
            );
        }
        let gate = b"No available accounts: this group only allows Claude Code clients";
        assert_eq!(recovery_policy(503, gate), "recovery");
        assert_eq!(
            recovery_policy(503, b"No available accounts"),
            "recovery_cooldown"
        );
        for message in [
            "upstream queued isQueued: true queueCount: 2",
            "upstream access forbidden",
            "extra_body: extra inputs are not permitted",
            "tool call history is incomplete",
            "no deployments available for this package",
            "route concurrency limit reached",
            "本站只收文本，请去掉图片、音频、文件等非文本内容",
        ] {
            assert_eq!(
                recovery_policy(400, message.as_bytes()),
                "recovery",
                "{message}"
            );
        }
        assert_eq!(
            recovery_policy(403, b"403 forbidden content policy violation"),
            "recovery_cooldown"
        );
        assert_eq!(recovery_policy(500, b"content policy violation"), "error");
        assert_eq!(
            recovery_policy(413, b"request body storage capacity exhausted"),
            "recovery_cooldown"
        );
        assert_eq!(
            recovery_policy(502, b"error sending request: connection reset"),
            "recovery"
        );
        assert_eq!(
            recovery_policy(400, b"rate limit, please retry later"),
            "recovery_cooldown"
        );
        assert_eq!(
            recovery_policy(400, b"Service temporarily unavailable"),
            "recovery_cooldown"
        );
    }

    #[test]
    fn recovery_policy_honors_the_runtime_policy_settings() {
        let configured = |key: &str| match key {
            "YOUNG_ROUTER_RECOVERY_POLICY_BALANCE"
            | "YOUNG_ROUTER_RECOVERY_POLICY_RATE_LIMIT"
            | "YOUNG_ROUTER_RECOVERY_POLICY_SERVER"
            | "YOUNG_ROUTER_RECOVERY_POLICY_NETWORK"
            | "YOUNG_ROUTER_RECOVERY_POLICY_REQUEST_ERROR" => Some("error".to_owned()),
            _ => None,
        };
        assert_eq!(
            recovery_policy_with(402, b"insufficient balance", configured),
            "error"
        );
        assert_eq!(
            recovery_policy_with(429, b"rate limit", configured),
            "error"
        );
        assert_eq!(
            recovery_policy_with(503, b"upstream failed", configured),
            "error"
        );
        assert_eq!(
            recovery_policy_with(0, b"connection reset by peer", configured),
            "error"
        );
        assert_eq!(
            recovery_policy_with(404, b"404 page not found", configured),
            "error"
        );

        let rate_recovery = |key: &str| {
            (key == "YOUNG_ROUTER_RECOVERY_POLICY_RATE_LIMIT").then(|| "recovery".to_owned())
        };
        assert_eq!(
            recovery_policy_with(429, b"rate limit", rate_recovery),
            "recovery"
        );
        assert_eq!(
            recovery_policy_with(
                429,
                b"rate limit, quota resets in 30 minutes",
                rate_recovery
            ),
            "recovery_cooldown"
        );
        assert_eq!(
            recovery_policy_with(
                429,
                b"rate limit, quota resets in 30 seconds",
                rate_recovery
            ),
            "recovery"
        );
    }

    #[test]
    fn trace_reason_matches_original_status_wording_branches() {
        assert_eq!(trace_reason(500, b"some error"), "upstream-status-500");
        assert_eq!(trace_reason(429, b"rate limit"), "upstream-status-429");
        assert_eq!(
            trace_reason(400, b"context_length_exceeded"),
            "context-size-refused"
        );
        assert_eq!(
            trace_reason(413, b"payload too large"),
            "upstream-request-body-too-large"
        );
        assert_eq!(
            trace_reason(
                400,
                b"the reasoning_text in the thinking mode must be passed back to the api."
            ),
            "other"
        );
    }

    #[test]
    fn trace_reason_names_image_generation_exhaustion_and_capability_refusals() {
        assert_eq!(
            trace_reason(
                400,
                b"All configured deployments for this model rejected the image_generation tool."
            ),
            "image-generation-tool-all-deployments-unsupported"
        );
        assert_eq!(
            trace_reason(400, b"image_generation runtime fallback"),
            "image-generation-tool-runtime-fallback"
        );
        assert_eq!(
            trace_reason(
                422,
                b"invalid_request_error: unsupported tool type image_generation"
            ),
            "image-parameter-or-capability-bad-request"
        );
        assert_eq!(
            trace_reason(400, b"unsupported image size 1792x1024"),
            "image-parameter-or-capability-bad-request"
        );
    }

    #[test]
    fn tool_summary_merges_additional_tools_and_exposes_namespace_children() {
        let body = json!({
            "tools": [],
            "input": [
                {"type": "additional_tools", "role": "developer", "tools": [
                    {"type": "custom", "name": "exec", "description": "SECRET_TOOL_DESCRIPTION"},
                    {"type": "namespace", "name": "collaboration", "tools": [
                        {"type": "function", "name": "spawn_agent", "parameters": {"secret": "SECRET"}}
                    ]}
                ]},
                {"role": "user", "content": "Use the available tools."}
            ],
            "parallel_tool_calls": false
        });

        let tools = trace_tool_summary(&body);
        assert_eq!(tools["count"], 2);
        assert_eq!(tools["top_level_count"], 0);
        assert_eq!(tools["additional_tools_count"], 2);
        assert_eq!(tools["origins"], json!(["additional_tools"]));
        assert_eq!(tools["types"], json!(["custom", "namespace"]));
        assert_eq!(
            tools["names"],
            json!(["exec", "collaboration", "spawn_agent"])
        );
        assert_eq!(
            tools["exposed"][0],
            json!({"type": "custom", "name": "exec"})
        );
        assert_eq!(
            tools["exposed"][1],
            json!({"type": "namespace", "name": "collaboration"})
        );
        assert_eq!(
            tools["exposed"][2],
            json!({"type": "function", "name": "spawn_agent", "namespace": "collaboration"})
        );
        assert_eq!(tools["has_image_generation_tool"], false);
        assert_eq!(tools.to_string().contains("SECRET_TOOL_DESCRIPTION"), false);
    }

    #[test]
    fn preview_skips_internal_context_and_scans_the_tail() {
        let mut items = (0..90)
            .map(|index| json!({"role":"user","content":format!("old context item {index}")}))
            .collect::<Vec<_>>();
        items.push(json!({"role":"assistant","content":"assistant tail"}));
        items.push(json!({"role":"user","content":[{"type":"input_text","text":"real latest user request marker"}]}));
        let source = Value::Array(items);
        let (latest, truncated) = latest_user_block(&source).unwrap();
        assert_eq!(latest, "real latest user request marker");
        assert!(!truncated);

        let source = json!([
            {"role": "user", "content": "actual user request marker"},
            {"role": "user", "content": "Another language model started to solve this problem and produced a summary of its thinking process."}
        ]);
        assert_eq!(
            latest_user_block(&source).unwrap().0,
            "actual user request marker"
        );
        assert_eq!(internal_context_block_count(&source), 1);
    }

    #[test]
    fn input_shape_reports_counts_lengths_and_inline_image_sizes() {
        let source = json!([
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "hello"},
                {"type": "input_image", "image_url": "data:image/png;base64,abcdef"}
            ]},
            {"type": "function_call", "name": "lookup", "arguments": "{\"q\":1}", "call_id": "c1"},
            "hello string"
        ]);
        let shape = input_shape(&source);
        assert_eq!(shape["kind"], "list");
        assert_eq!(shape["item_count"], 3);
        assert_eq!(shape["top_type_counts"]["message"], 1);
        assert_eq!(shape["top_type_counts"]["function_call"], 1);
        assert_eq!(shape["top_type_counts"]["str"], 1);
        assert_eq!(shape["role_counts"]["user"], 1);
        assert_eq!(shape["content_type_counts"]["list"], 1);
        assert_eq!(shape["content_part_type_counts"]["input_text"], 1);
        assert_eq!(shape["content_part_type_counts"]["input_image"], 1);
        assert_eq!(shape["tool_call_count"], 1);
        assert_eq!(shape["tool_output_count"], 0);
        assert_eq!(shape["inline_image_count"], 1);
        assert_eq!(shape["inline_image_base64_chars"], 6);
        assert_eq!(shape["total_text_len"], 45);
        assert_eq!(shape["longest_text_len"], 26);
        assert_eq!(shape["p95_text_len"], 26);
        assert_eq!(shape["sample_items"].as_array().unwrap().len(), 3);
        assert_eq!(
            shape["sample_items"][0]["part_types"],
            json!(["input_text", "input_image"])
        );
        assert_eq!(shape["sample_truncated_middle"], false);
    }

    #[test]
    fn input_shape_counts_unicode_and_only_the_first_four_non_null_cache_marks() {
        let mut blocks = vec![json!({"type":"text", "text":"中"}); 21];
        blocks[0]["cache_control"] = Value::Null;
        blocks[1]["text"] = json!("汉字");
        blocks[2]["text"] = json!(42);
        blocks[3]["text"] = json!("汉字");
        for block in &mut blocks[1..=5] {
            block["cache_control"] = json!({});
        }
        blocks[19] = json!("private");
        let shape = input_shape(&json!([{"role":"user", "content":blocks}]));
        let sample = &shape["sample_items"][0];
        assert_eq!(sample["part_count"], 21);
        assert_eq!(
            sample["cache_breakpoints"],
            json!([
                {"index":1, "prefix_chars":3}, {"index":2, "prefix_chars":3},
                {"index":3, "prefix_chars":5}, {"index":4, "prefix_chars":6}
            ])
        );
        assert_eq!(sample["largest_text_index"], 1);
        assert_eq!(sample["tail_text_lengths"], json!([1, 1, 1, 1, 0, 1]));
        assert!(!shape.to_string().contains("private"));
    }

    #[test]
    fn input_shape_reports_block_history_only_for_a_single_message_over_twenty_parts() {
        let parts = vec![json!({"type":"image"}); 21];
        let long = json!({"role":"user", "content":parts});
        let short = json!({"role":"user", "content":parts[..20]});
        for source in [json!([short]), json!([long, short])] {
            let shape = input_shape(&source);
            for sample in shape["sample_items"].as_array().unwrap() {
                for key in [
                    "part_count",
                    "cache_breakpoints",
                    "tail_text_lengths",
                    "largest_text_index",
                ] {
                    assert!(sample.get(key).is_none());
                }
            }
        }
        let shape = input_shape(&json!([long]));
        let sample = &shape["sample_items"][0];
        assert_eq!(sample["cache_breakpoints"], json!([]));
        assert_eq!(sample["largest_text_index"], 0);
    }

    #[test]
    fn request_has_image_input_matches_the_unbounded_original_walk() {
        assert!(request_has_image_input(&json!({
            "input": [{"role": "user", "content": [{"type": "input_image"}]}]
        })));
        assert!(request_has_image_input(&json!({
            "messages": [{"role": "user", "content": [{"image_url": {"url": "https://x/y.png"}}]}]
        })));
        assert!(!request_has_image_input(&json!({"input": "hello"})));

        // The original `_value_has_image_input` recurses without a depth cap;
        // the previous local copy stopped at 32 levels and missed deeper input.
        let mut nested = json!({"type": "input_image"});
        for _ in 0..48 {
            nested = json!([nested]);
        }
        assert!(request_has_image_input(&json!({"input": nested})));
    }
}
