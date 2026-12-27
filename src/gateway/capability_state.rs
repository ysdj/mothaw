//! Shared route-capability memories backed by deployment-cooldowns.json.
//!
//! The original proxy remembers three kinds of short-lived upstream evidence in
//! the same locked document: Codex compaction capability, image-generation
//! tool rejection, and hosted web-search rejection.  These helpers keep the
//! original cache keys and TTL semantics while the gateway supplies the actual
//! request context.

use crate::wire::Wire;
use crate::{Shared, config::Route};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const COMPACTION_TTL_ENV: &str = "YOUNG_ROUTER_CODEX_COMPACTION_CAPABILITY_TTL_SECONDS";
const COMPACTION_DEFAULT_TTL: f64 = 1800.0;
const IMAGE_TOOL_TTL_ENV: &str = "YOUNG_ROUTER_IMAGE_TOOL_UNSUPPORTED_TTL_SECONDS";
const IMAGE_TOOL_DEFAULT_TTL: f64 = 600.0;
const WEB_SEARCH_TTL_ENV: &str = "YOUNG_ROUTER_WEB_SEARCH_UNSUPPORTED_TTL_SECONDS";
const WEB_SEARCH_DEFAULT_TTL: f64 = 600.0;
const COMPACTION_PROBE_KEY: &str = "young_router_codex_compaction_capability_probe";

const HOSTED_WEB_SEARCH_TYPES: [&str; 2] = ["web_search", "web_search_preview"];
const PROVIDER_NATIVE_WEB_SEARCH_TYPES: [&str; 3] = [
    "openrouter:web_search",
    "openrouter.web_search",
    "openrouter_web_search",
];

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub(super) fn unix_now() -> f64 {
    now()
}

fn ttl_seconds(name: &str, default: f64) -> f64 {
    let raw = std::env::var(name).unwrap_or_default();
    let value = raw.trim();
    if value.is_empty() {
        return default;
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|parsed| parsed.is_finite())
        .map(|parsed| parsed.max(0.0))
        .unwrap_or(default)
}

pub(super) fn state_path(app: &Shared) -> PathBuf {
    crate::runtime_store::state::deployment_cooldown_path()
        .unwrap_or_else(|| app.runtime.join("deployment-cooldowns.json"))
}

/// Shape the route fields the original `_trace_deployment` includes in
/// capability-filter trace records.  These records are inspected alongside
/// cooldown filters, so losing provider/order/marker fields leaves the trace
/// unable to explain why a candidate was removed.
pub(super) fn trace_deployment(route: &Route) -> Value {
    let info = &route.info;
    json!({
        "id": route.id,
        "token": route.id,
        "provider": info.get("provider").cloned().unwrap_or(Value::Null),
        "api_key_name": info.get("api_key_name").cloned().unwrap_or(Value::Null),
        "order": route.order,
        "model": route.stored_model,
        "api_base": route.base,
        "route_key": info.get("route_key").cloned().unwrap_or(Value::Null),
        "supports_responses_image_generation_tool": info
            .get("supports_responses_image_generation_tool")
            .cloned()
            .unwrap_or(Value::Null),
        "upstream_url_surface": info.get("upstream_url_surface").cloned().unwrap_or(Value::Null),
        "upstream_protocol_mode": info
            .get("upstream_protocol_mode")
            .cloned()
            .unwrap_or_else(|| json!("fallback")),
        "supports_responses_image_input": info
            .get("supports_responses_image_input")
            .cloned()
            .unwrap_or(Value::Null),
        "supports_responses_hosted_tools": info
            .get("supports_responses_hosted_tools")
            .cloned()
            .unwrap_or(Value::Null),
        "supports_responses_client_tools": info
            .get("supports_responses_client_tools")
            .cloned()
            .unwrap_or(Value::Null),
        "supports_responses_web_search": info
            .get("supports_responses_web_search")
            .cloned()
            .unwrap_or(Value::Null),
        "supports_web_search": info
            .get("supports_web_search")
            .cloned()
            .unwrap_or(Value::Null),
        "supports_vision": info.get("supports_vision").cloned().unwrap_or(Value::Null),
    })
}

fn deployment_key(route: &Route) -> Option<String> {
    let id = route.id.trim();
    if !id.is_empty() {
        return Some(format!("id:{id}"));
    }
    route.info["route_key"]
        .as_str()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(|key| format!("route:{key}"))
}

pub(super) fn structured_compaction(body: &Value) -> bool {
    body["input"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["type"].as_str() == Some("compaction_trigger"))
    })
}

fn metadata_probe_marker(value: &Value, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    match value {
        Value::Object(object) => {
            if object.get(COMPACTION_PROBE_KEY) == Some(&Value::Bool(true)) {
                return true;
            }
            [
                "litellm_metadata",
                "metadata",
                "extra_body",
                "litellm_params",
            ]
            .iter()
            .any(|key| {
                object
                    .get(*key)
                    .is_some_and(|nested| metadata_probe_marker(nested, depth + 1))
            })
        }
        _ => false,
    }
}

pub(super) fn compaction_probe(body: &Value) -> bool {
    metadata_probe_marker(body, 0)
}

fn is_official_openai_route(route: &Route) -> bool {
    if let Some(host) = reqwest::Url::parse(&route.base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    {
        return host.eq_ignore_ascii_case("api.openai.com");
    }
    matches!(
        route.custom_provider.trim().to_ascii_lowercase().as_str(),
        "" | "openai" | "chatgpt"
    )
}

pub(super) fn needs_compaction_capability_probe(route: &Route, body: &Value) -> bool {
    structured_compaction(body) && !compaction_probe(body) && !is_official_openai_route(route)
}

pub(super) fn compaction_cache_key(route: &Route) -> Option<String> {
    deployment_key(route).map(|key| format!("{key}|surface:openai/responses"))
}

pub(super) fn compaction_status(app: &Shared, route: &Route) -> Option<String> {
    if ttl_seconds(COMPACTION_TTL_ENV, COMPACTION_DEFAULT_TTL) <= 0.0 {
        return None;
    }
    let key = compaction_cache_key(route)?;
    crate::runtime_store::state::compaction_capability_status(&state_path(app), &key, now())
        .ok()
        .flatten()
}

fn compaction_lease_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}:{nanos}", std::process::id())
}

/// Serialize the one-time capability probe through the shared state document.
///
/// The original proxy uses the state file as the cross-worker lock: the first
/// caller records a short-lived probing lease, every concurrent caller waits
/// for the final state, and only the lease owner may write the verdict.  A
/// timed-out or failed probe releases its lease so another request can try.
pub(super) async fn ensure_compaction_capability(
    app: &Shared,
    route: &Route,
    model: &str,
    route_key: &str,
    account_id: Option<&str>,
    body: &Value,
) -> String {
    let ttl = ttl_seconds(COMPACTION_TTL_ENV, COMPACTION_DEFAULT_TTL);
    let Some(key) = compaction_cache_key(route) else {
        return probe_compaction_capability(app, route, model, route_key, account_id)
            .await
            .to_owned();
    };
    if ttl <= 0.0 {
        return probe_compaction_capability(app, route, model, route_key, account_id)
            .await
            .to_owned();
    }
    loop {
        let lease = compaction_lease_id();
        let decision = crate::runtime_store::state::claim_compaction_probe(
            &state_path(app),
            &key,
            Some(route.id.as_str()),
            route.info["route_key"].as_str(),
            &lease,
            now(),
        );
        match decision {
            Ok(crate::runtime_store::state::CompactionProbe::Cached(status)) => {
                app.activity.record(
                    "route-trace",
                    super::codex_contract::route_trace(
                        body,
                        "codex_compaction_capability_cache_hit",
                        json!({
                            "model":model,
                            "deployment_id":route.id,
                            "route_key":route.info.get("route_key").cloned().unwrap_or(Value::Null),
                            "status":status
                        }),
                    ),
                );
                return status;
            }
            Ok(crate::runtime_store::state::CompactionProbe::Waiting) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            Ok(crate::runtime_store::state::CompactionProbe::Probe(lease_id)) => {
                let status =
                    probe_compaction_capability(app, route, model, route_key, account_id).await;
                if matches!(status, "supported" | "unsupported") {
                    let recorded_at = now();
                    let recorded = crate::runtime_store::state::record_compaction_capability(
                        &state_path(app),
                        &key,
                        Some(route.id.as_str()),
                        route.info["route_key"].as_str(),
                        status,
                        Some(lease_id.as_str()),
                        recorded_at,
                        ttl,
                    )
                    .unwrap_or(false);
                    if recorded {
                        app.activity.record(
                            "route-trace",
                            super::codex_contract::route_trace(
                                body,
                                "codex_compaction_capability_recorded",
                                json!({
                                    "model":model,
                                    "deployment_id":route.id,
                                    "route_key":route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                    "status":status,
                                    "ttl_seconds":ttl,
                                    "expires_at":recorded_at + ttl
                                }),
                            ),
                        );
                    }
                } else {
                    let _ = crate::runtime_store::state::release_compaction_probe(
                        &state_path(app),
                        &key,
                        &lease_id,
                        now(),
                    );
                }
                return status.to_owned();
            }
            Err(_) => {
                return probe_compaction_capability(app, route, model, route_key, account_id)
                    .await
                    .to_owned();
            }
        }
    }
}

pub(super) fn remember_compaction_status(app: &Shared, route: &Route, status: &str) -> bool {
    let ttl = ttl_seconds(COMPACTION_TTL_ENV, COMPACTION_DEFAULT_TTL);
    if ttl <= 0.0 || !matches!(status, "supported" | "unsupported") {
        return false;
    }
    let Some(key) = compaction_cache_key(route) else {
        return false;
    };
    crate::runtime_store::state::record_compaction_capability(
        &state_path(app),
        &key,
        Some(route.id.as_str()),
        route.info["route_key"].as_str(),
        status,
        None,
        now(),
        ttl,
    )
    .unwrap_or(false)
}

/// A deterministic 400 from a real non-OpenAI structured compaction is
/// evidence that a previously probed route cannot complete the encrypted
/// compaction protocol. Signature failures and context-size errors are not
/// capability evidence.
pub(super) fn compaction_failure_marks_unsupported(
    app: &Shared,
    route: &Route,
    status: u16,
    text: &str,
) -> bool {
    if status != 400 || compaction_status(app, route).as_deref() != Some("supported") || {
        let lower = text.to_ascii_lowercase();
        lower.contains("thinking_signature_invalid")
            || lower.contains("invalid_signature")
            || lower.contains("context_length")
            || lower.contains("context length")
            || lower.contains("too many tokens")
    } {
        return false;
    }
    remember_compaction_status(app, route, "unsupported")
}

fn valid_compaction_output(output: &Value) -> bool {
    let Some(items) = output.as_array() else {
        return false;
    };
    let mut compaction = items.iter().filter(|item| {
        matches!(
            item.get("type").and_then(Value::as_str),
            Some("compaction" | "compaction_summary")
        )
    });
    let Some(item) = compaction.next() else {
        return false;
    };
    compaction.next().is_none()
        && item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
}

fn compaction_probe_output(bytes: &[u8]) -> Option<bool> {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if let Some(output) = value.get("output") {
            return Some(valid_compaction_output(output));
        }
        if value.get("type").and_then(Value::as_str) == Some("response.completed") {
            return Some(valid_compaction_output(&value["response"]["output"]));
        }
    }
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("response.completed") {
            continue;
        }
        return Some(valid_compaction_output(&value["response"]["output"]));
    }
    None
}

fn compaction_probe_failed_status(bytes: &[u8]) -> Option<&'static str> {
    fn from_event(value: &Value) -> Option<&'static str> {
        if value.get("type").and_then(Value::as_str) != Some("response.failed") {
            return None;
        }
        let error = &value["response"]["error"];
        if !error.is_object() {
            return Some("unknown");
        }
        if error["status_code"]
            .as_u64()
            .is_some_and(|status| matches!(status, 404 | 405 | 415 | 422))
        {
            return Some("unsupported");
        }
        let text = ["code", "type", "message"]
            .iter()
            .filter_map(|key| error.get(*key))
            .map(|value| value.as_str().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if [
            "compaction",
            "unsupported",
            "not support",
            "invalid input",
            "invalid request",
            "unknown field",
        ]
        .iter()
        .any(|marker| text.contains(marker))
        {
            return Some("unsupported");
        }
        Some("unknown")
    }
    if let Ok(value) = serde_json::from_slice::<Value>(bytes)
        && let Some(status) = from_event(&value)
    {
        return Some(status);
    }
    for line in String::from_utf8_lossy(bytes).lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        if let Some(status) = from_event(&value) {
            return Some(status);
        }
    }
    None
}

fn probe_failure_status(status: u16, text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if matches!(status, 404 | 405 | 415 | 422)
        || [
            "compaction",
            "unsupported",
            "not support",
            "invalid input",
            "invalid request",
            "unknown field",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        "unsupported"
    } else {
        "unknown"
    }
}

/// Send the tiny history-free probe the original uses before forwarding a
/// structured compaction to a third-party Responses route.
pub(super) async fn probe_compaction_capability(
    app: &Shared,
    route: &Route,
    model: &str,
    route_key: &str,
    account_id: Option<&str>,
) -> &'static str {
    let endpoint = crate::wire::endpoint_for(&route.base, "responses");
    let payload = json!({
        "model": model,
        "input": [{
            "type": "compaction_trigger",
            "id": "young-router-compaction-capability-probe"
        }],
        "stream": true,
        "tools": [],
        "client_metadata": {
            "x-codex-turn-metadata": "{\"request_kind\":\"compaction\"}"
        },
        "litellm_metadata": {
            "young_router_codex_compaction_capability_probe": true
        },
        "_verified_fallback_deployment_ids": if route.id.trim().is_empty() {
            Vec::<&str>::new()
        } else {
            vec![route.id.as_str()]
        }
    });
    let mut builder = app.client.post(endpoint).json(&payload);
    if !route_key.is_empty() {
        builder = builder.bearer_auth(route_key);
    }
    if let Some(account_id) = account_id {
        builder = builder.header("ChatGPT-Account-Id", account_id);
    }
    let exchange = async {
        let response = builder.send().await.ok()?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.ok()?;
        Some((status, bytes))
    };
    let Some((status, bytes)) = tokio::time::timeout(std::time::Duration::from_secs(15), exchange)
        .await
        .ok()
        .flatten()
    else {
        return "unknown";
    };
    if !(200..300).contains(&status) {
        return probe_failure_status(status, &String::from_utf8_lossy(&bytes));
    }
    if let Some(status) = compaction_probe_failed_status(&bytes) {
        return status;
    }
    match compaction_probe_output(&bytes) {
        Some(true) => "supported",
        Some(false) => "unsupported",
        None => "unknown",
    }
}

pub(super) fn request_has_image_generation_tool(body: &Value) -> bool {
    body["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool["type"].as_str() == Some("image_generation"))
    })
}

pub(super) fn image_tool_blocked_state(app: &Shared, route: &Route) -> Option<Value> {
    if ttl_seconds(IMAGE_TOOL_TTL_ENV, IMAGE_TOOL_DEFAULT_TTL) <= 0.0 {
        return None;
    }
    let Some(key) = deployment_key(route) else {
        return None;
    };
    crate::runtime_store::state::image_tool_unsupported_state(&state_path(app), &key, now())
        .ok()
        .flatten()
}

pub(super) fn image_tool_blocked(app: &Shared, route: &Route) -> bool {
    image_tool_blocked_state(app, route).is_some()
}

pub(super) fn image_tool_filter_trace_entry(route: &Route, state: &Value) -> Value {
    let mut entry = trace_deployment(route);
    if let (Some(key), Some(object)) = (deployment_key(route), entry.as_object_mut()) {
        object.insert("image_tool_unsupported_key".into(), json!(key));
        let expires_at = state["expires_at"].as_f64().unwrap_or_default();
        let remaining = (expires_at - now()).max(0.0);
        object.insert(
            "image_tool_unsupported_remaining_seconds".into(),
            json!((remaining * 1000.0).round() / 1000.0),
        );
        object.insert(
            "image_tool_unsupported_expires_at".into(),
            json!((expires_at * 1000.0).round() / 1000.0),
        );
    }
    entry
}

pub(super) fn is_image_generation_tool_capability_error(status: u16, bytes: &[u8]) -> bool {
    if !matches!(status, 400 | 404 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if [
        "content_policy",
        "content policy",
        "content-policy",
        "contentpolicy",
        "content management policy",
        "content filtering",
        "content filter",
        "policy_violation",
        "policy violation",
        "safety policy",
        "safety system",
        "safety guidelines",
        "safety_violation",
        "prompt violates",
        "prompt violation",
        "violates our policy",
        "violates the policy",
        "violates policy",
        "violates safety",
        "violates content",
        "blocked by safety",
        "blocked for safety",
        "blocked due to safety",
        "content moderation",
        "moderation blocked",
        "unsafe prompt",
        "unsafe content",
        "not allowed by policy",
        "disallowed content",
        "disallowed prompt",
    ]
    .iter()
    .any(|marker| text.contains(marker))
    {
        return false;
    }
    if text.is_empty() || crate::responses_bridge::is_responses_schema_unsupported(status, bytes) {
        return false;
    }
    let mentions_image_tool = [
        "image_generation",
        "image generation",
        "image_generation_tool",
        "image generation tool",
        "imagegen",
        "gpt-image",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    if !mentions_image_tool {
        return false;
    }
    [
        "unsupported tool",
        "unsupported tool type",
        "unsupported_tool",
        "tool not supported",
        "tool is not supported",
        "tool unsupported",
        "unknown tool",
        "invalid tool type",
        "tool type is invalid",
        "not available",
        "isn't available",
        "is not available",
        "not directly exposed",
        "does not support",
        "doesn't support",
        "not support image",
        "requires an image model",
        "no access to",
        "without access to",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

pub(super) fn remember_image_tool_unsupported(app: &Shared, route: &Route) -> Option<Value> {
    remember_image_tool_unsupported_parts(app, &route.id, &route.info["route_key"])
}

/// The cache key original `_image_generation_tool_unsupported_key_for_deployment`
/// derives from a deployment: the deployment id wins, its route key is the
/// fallback identity.
pub(super) fn image_tool_unsupported_key(route: &Route) -> Option<String> {
    deployment_key(route)
}

pub(super) fn image_tool_unsupported_key_from_parts(
    deployment_id: &str,
    route_key: &Value,
) -> Option<String> {
    let id = deployment_id.trim();
    if !id.is_empty() {
        return Some(format!("id:{id}"));
    }
    route_key
        .as_str()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(|key| format!("route:{key}"))
}

pub(super) fn remember_image_tool_unsupported_parts(
    app: &Shared,
    deployment_id: &str,
    route_key: &Value,
) -> Option<Value> {
    let ttl = ttl_seconds(IMAGE_TOOL_TTL_ENV, IMAGE_TOOL_DEFAULT_TTL);
    if ttl <= 0.0 {
        return None;
    }
    let Some(key) = image_tool_unsupported_key_from_parts(deployment_id, route_key) else {
        return None;
    };
    let detected_at = now();
    let state = json!({
        "deployment_id": deployment_id,
        "route_key": route_key,
        "detected_at": detected_at,
        "expires_at": detected_at + ttl,
    });
    crate::runtime_store::state::record_image_tool_unsupported(
        &state_path(app),
        &key,
        state.clone(),
        detected_at,
    )
    .ok()
    .map(|_| state)
}

/// Original `_image_generation_tool_all_deployments_unsupported`: true once
/// every configured deployment of the model group has been recorded as
/// refusing the image-generation tool, through either this request's
/// metadata list or the shared rejection cache.
pub(super) fn image_generation_tool_all_deployments_unsupported(
    app: &Shared,
    cfg: &crate::config::Config,
    model: &str,
    request: &Value,
) -> bool {
    if !request_has_image_generation_tool(request) {
        return false;
    }
    let deployments: Vec<&Route> = cfg
        .routes
        .iter()
        .filter(|route| route.name == model)
        .collect();
    if deployments.is_empty() {
        return false;
    }
    let mut unsupported =
        super::image_generation::image_generation_tool_unsupported_metadata_keys(request);
    for route in &deployments {
        if image_tool_blocked(app, route)
            && let Some(key) = deployment_key(route)
        {
            unsupported.insert(key);
        }
    }
    deployments
        .iter()
        .filter_map(|route| deployment_key(route))
        .all(|key| unsupported.contains(&key))
}

fn web_search_family_type(kind: Option<&str>) -> Option<&'static str> {
    let kind = kind?;
    if HOSTED_WEB_SEARCH_TYPES.contains(&kind) {
        Some("hosted")
    } else if PROVIDER_NATIVE_WEB_SEARCH_TYPES.contains(&kind) {
        Some("provider_native")
    } else {
        None
    }
}

fn input_web_search_families(value: &Value, depth: usize) -> (bool, bool) {
    if depth > 8 {
        return (false, false);
    }
    match value {
        Value::Array(items) => {
            let mut hosted = false;
            let mut native = false;
            for item in items {
                let (h, n) = input_web_search_families(item, depth + 1);
                hosted |= h;
                native |= n;
            }
            (hosted, native)
        }
        Value::Object(object) => {
            let mut hosted = false;
            let mut native = false;
            match web_search_family_type(object.get("type").and_then(Value::as_str)) {
                Some("hosted") => hosted = true,
                Some("provider_native") => native = true,
                _ => {}
            }
            for key in ["tools", "input", "items", "output"] {
                if let Some(nested) = object
                    .get(key)
                    .filter(|value| value.is_object() || value.is_array())
                {
                    let (h, n) = input_web_search_families(nested, depth + 1);
                    hosted |= h;
                    native |= n;
                }
            }
            (hosted, native)
        }
        _ => (false, false),
    }
}

pub(super) fn web_search_family(body: &Value) -> String {
    let mut hosted = body.get("web_search_options").is_some();
    let mut native = false;
    if let Some(tools) = body["tools"].as_array() {
        for tool in tools {
            match web_search_family_type(tool["type"].as_str()) {
                Some("hosted") => hosted = true,
                Some("provider_native") => native = true,
                _ => {}
            }
        }
    }
    let (input_hosted, input_native) = input_web_search_families(&body["input"], 0);
    hosted |= input_hosted;
    native |= input_native;
    match (hosted, native) {
        (true, true) => "hosted+provider_native",
        (true, false) => "hosted",
        (false, true) => "provider_native",
        (false, false) => "unknown",
    }
    .to_owned()
}

pub(super) fn request_has_web_search(body: &Value) -> bool {
    body.get("web_search_options").is_some()
        || web_search_family(body) != "unknown"
        || body["tools"].as_array().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| web_search_family_type(tool["type"].as_str()).is_some())
        })
}

fn web_search_surface(route: &Route, wire: Wire) -> String {
    if let Some(surface) = route.info["upstream_url_surface"]
        .as_str()
        .filter(|surface| !surface.is_empty())
    {
        return surface.to_owned();
    }
    match wire {
        Wire::Responses => "openai/responses",
        Wire::Chat => "openai/chat",
        Wire::Messages => "anthropic",
        Wire::Images => "openai/responses",
    }
    .to_owned()
}

pub(super) fn route_has_chat_surface(route: &Route) -> bool {
    route
        .info
        .get("upstream_url_surface")
        .and_then(Value::as_str)
        .is_some_and(|surface| matches!(surface, "openai/chat" | "anthropic"))
        || route
            .info
            .get("supported_upstream_url_surfaces")
            .and_then(Value::as_array)
            .is_some_and(|surfaces| {
                surfaces
                    .iter()
                    .any(|surface| matches!(surface.as_str(), Some("openai/chat" | "anthropic")))
            })
        || route
            .info
            .get("upstream_protocol_mode")
            .and_then(Value::as_str)
            == Some("fallback")
}

fn web_search_cache_key(route: &Route, body: &Value, wire: Wire) -> Option<String> {
    deployment_key(route).map(|key| {
        format!(
            "{key}|surface:{}|family:{}",
            web_search_surface(route, wire),
            web_search_family(body)
        )
    })
}

pub(super) fn web_search_cache_key_for(route: &Route, body: &Value, wire: Wire) -> Option<String> {
    web_search_cache_key(route, body, wire)
}

pub(super) fn web_search_unsupported_cached(
    app: &Shared,
    route: &Route,
    body: &Value,
    wire: Wire,
) -> Option<Value> {
    if ttl_seconds(WEB_SEARCH_TTL_ENV, WEB_SEARCH_DEFAULT_TTL) <= 0.0
        || !request_has_web_search(body)
    {
        return None;
    }
    let Some(key) = web_search_cache_key(route, body, wire) else {
        return None;
    };
    crate::runtime_store::state::web_search_tool_unsupported_state(&state_path(app), &key, now())
        .ok()
        .flatten()
}

pub(super) fn remember_web_search_tool_unsupported(
    app: &Shared,
    route: &Route,
    body: &Value,
    wire: Wire,
) -> Option<Value> {
    let ttl = ttl_seconds(WEB_SEARCH_TTL_ENV, WEB_SEARCH_DEFAULT_TTL);
    if ttl <= 0.0 || !request_has_web_search(body) {
        return None;
    }
    let Some(key) = web_search_cache_key(route, body, wire) else {
        return None;
    };
    let detected_at = now();
    let surface = web_search_surface(route, wire);
    let family = web_search_family(body);
    let state = json!({
        "status": "unsupported",
        "deployment_id": route.id,
        "route_key": route.info["route_key"],
        "surface": surface,
        "family": family,
        "detected_at": detected_at,
        "expires_at": detected_at + ttl,
    });
    crate::runtime_store::state::record_web_search_tool_unsupported(
        &state_path(app),
        &key,
        state.clone(),
        detected_at,
    )
    .ok()
    .map(|_| state)
}

fn trace_text_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(trace_text_content)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Value::Object(object) => ["text", "content", "output_text"]
            .iter()
            .find_map(|key| object.get(*key).map(trace_text_content))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn trace_preview_limit() -> usize {
    std::env::var("YOUNG_ROUTER_ROUTE_TRACE_PREVIEW_CHARS")
        .ok()
        .and_then(|value| value.trim().parse::<isize>().ok())
        .map(|value| value.clamp(80, 2000) as usize)
        .unwrap_or(2000)
}

/// A compact form of the original trace request summary attached to the
/// web-search cache-hit trace. It keeps the request context fields used by
/// route-trace consumers without copying prompts or tool schemas unfiltered.
pub(super) fn trace_request_summary_for_web_search(
    body: &Value,
    model_group: &str,
    route: &Route,
    state: &Value,
) -> Value {
    let input = body.get("input").or_else(|| body.get("messages"));
    let source = if body.get("input").is_some() {
        "input"
    } else if body.get("messages").is_some() {
        "messages"
    } else {
        "unknown"
    };
    let items = input.and_then(Value::as_array);
    let latest_user = items
        .and_then(|items| {
            items
                .iter()
                .rev()
                .find(|item| item["role"].as_str() == Some("user"))
        })
        .map(|item| trace_text_content(&item["content"]))
        .or_else(|| {
            input
                .filter(|value| value.is_string())
                .map(trace_text_content)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_default();
    let limit = trace_preview_limit();
    let truncated = latest_user.chars().count() > limit;
    let latest_user = latest_user.chars().take(limit).collect::<String>();
    let tools = body.get("tools").cloned().unwrap_or(Value::Null);
    let tool_count = tools.as_array().map_or(0, Vec::len);
    let has_web_search_tool = tools.as_array().is_some_and(|items| {
        items.iter().any(|tool| {
            tool["type"]
                .as_str()
                .is_some_and(|kind| kind == "web_search" || kind == "web_search_preview")
        })
    });
    let has_image_generation_tool = request_has_image_generation_tool(body);
    let effort = body["reasoning_effort"]
        .as_str()
        .or_else(|| body["reasoning"]["effort"].as_str());
    let surface = state
        .get("surface")
        .and_then(Value::as_str)
        .unwrap_or("openai/responses");
    json!({
        "model": body.get("model").cloned().unwrap_or_else(|| json!(model_group)),
        "model_group": model_group,
        "deployment_id": route.id,
        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
        "target_order": route.order,
        "excluded_deployment_ids": [],
        "preview": {
            "source": source,
            "latest_user": latest_user,
            "latest_user_kind": if latest_user.is_empty() { Value::Null } else { json!("user_request") },
            "latest_user_truncated": truncated,
            "preview": latest_user,
            "preview_truncated": truncated,
            "preview_limit": limit,
            "text_block_count": items.map_or(0, Vec::len),
            "message_count": items.map_or(0, Vec::len)
        },
        "input_shape": {
            "kind": if items.is_some() { "list" } else { "unknown" },
            "item_count": items.map_or(0, Vec::len)
        },
        "interface": {
            "client_surface": "responses",
            "effective_upstream_surface": surface,
            "requested_endpoint": "/v1/responses",
            "stream": body.get("stream").and_then(Value::as_bool).unwrap_or(false),
            "is_responses_api": true,
            "use_chat_completions_api": false,
            "upstream_url_surface": route.info.get("upstream_url_surface").cloned().unwrap_or(Value::Null),
            "upstream_protocol_mode": route.info.get("upstream_protocol_mode").cloned().unwrap_or_else(|| json!("fallback")),
            "supports_responses_web_search": route.info.get("supports_responses_web_search").cloned().unwrap_or(Value::Null),
            "supports_web_search": route.info.get("supports_web_search").cloned().unwrap_or(Value::Null)
        },
        "reasoning": {
            "present": body.get("reasoning").is_some() || body.get("reasoning_effort").is_some(),
            "effort": effort,
            "text_verbosity": body["text"]["verbosity"]
        },
        "tools": {
            "count": tool_count,
            "top_level_count": tool_count,
            "additional_tools_count": 0,
            "origins": if tool_count == 0 { json!([]) } else { json!(["top_level"]) },
            "types": super::responses_bridge::trace_tool_types(&tools),
            "names": super::responses_bridge::trace_tool_names(&tools),
            "has_web_search_tool": has_web_search_tool,
            "has_image_generation_tool": has_image_generation_tool,
            "has_web_search_options": body.get("web_search_options").is_some()
        },
        "metadata_flags": {}
    })
}

pub(super) fn trace_exception_summary(
    status: u16,
    bytes: &[u8],
    route: &Route,
    wire: Wire,
) -> Value {
    let mut value = super::reasoning_replay::trace_exception(status, bytes);
    if let Some(object) = value.as_object_mut() {
        object.insert("failed_deployment_id".into(), json!(route.id));
        object.insert(
            "failed_deployment_route_key".into(),
            route.info.get("route_key").cloned().unwrap_or(Value::Null),
        );
        object.insert("failed_deployment_order".into(), json!(route.order));
        object.insert(
            "failed_deployment_surface".into(),
            json!(match wire {
                Wire::Responses => "openai/responses",
                Wire::Chat => "openai/chat",
                Wire::Messages => "anthropic",
                Wire::Images => "openai/responses",
            }),
        );
        object.insert(
            "recovery_policy".into(),
            json!(super::trace_details::recovery_policy(status, bytes)),
        );
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_detection_only_matches_structured_compaction_requests() {
        assert!(structured_compaction(&json!({
            "input": [{"type": "message"}, {"type": "compaction_trigger"}]
        })));
        assert!(!structured_compaction(&json!({
            "client_metadata": {"x-codex-turn-metadata": "{\"request_kind\":\"compaction\"}"},
            "input": []
        })));
        assert!(compaction_probe(&json!({
            "litellm_metadata": {"young_router_codex_compaction_capability_probe": true}
        })));
    }

    #[test]
    fn image_tool_capability_error_requires_an_image_specific_unsupported_signal() {
        assert!(is_image_generation_tool_capability_error(
            422,
            br#"{"error":{"message":"invalid_request_error: unsupported tool type image_generation"}}"#
        ));
        assert!(!is_image_generation_tool_capability_error(
            400,
            br#"{"error":{"message":"unsupported image size 1792x1024"}}"#
        ));
        assert!(!is_image_generation_tool_capability_error(
            500,
            br#"{"error":{"message":"unsupported image_generation tool"}}"#
        ));
        assert!(!is_image_generation_tool_capability_error(
            400,
            br#"{"error":{"message":"content policy violation: image_generation tool unsupported"}}"#
        ));
    }

    #[test]
    fn web_search_family_includes_lifted_and_native_declarations() {
        let body = json!({
            "input": [{"type":"additional_tools","tools":[{"type":"openrouter:web_search"}]}]
        });
        assert_eq!(web_search_family(&body), "provider_native");
        assert!(request_has_web_search(&body));
        assert_eq!(
            web_search_family(&json!({
                "tools":[{"type":"web_search"}],
                "input":[{"type":"additional_tools","tools":[{"type":"openrouter:web_search"}]}]
            })),
            "hosted+provider_native"
        );
        assert_eq!(
            web_search_family(&json!({"web_search_options": {}})),
            "hosted"
        );
    }

    #[test]
    fn compaction_probe_requires_exactly_one_encrypted_compaction_item() {
        let valid = json!({
            "output": [{"type":"compaction","encrypted_content":"opaque"}]
        });
        assert_eq!(
            compaction_probe_output(valid.to_string().as_bytes()),
            Some(true)
        );
        let invalid = json!({
            "output": [
                {"type":"compaction","encrypted_content":"opaque"},
                {"type":"compaction_summary","encrypted_content":"other"}
            ]
        });
        assert_eq!(
            compaction_probe_output(invalid.to_string().as_bytes()),
            Some(false)
        );
        assert_eq!(probe_failure_status(422, "bad request"), "unsupported");
        assert_eq!(probe_failure_status(401, "API key is invalid"), "unknown");

        let failed = json!({
            "type":"response.failed",
            "response":{"error":{"status_code":422,"message":"bad request"}}
        });
        assert_eq!(
            compaction_probe_failed_status(format!("data: {failed}\n\n").as_bytes()),
            Some("unsupported")
        );
        let failed_unknown = json!({
            "type":"response.failed",
            "response":{"error":{"status_code":401,"message":"API key is invalid"}}
        });
        assert_eq!(
            compaction_probe_failed_status(failed_unknown.to_string().as_bytes()),
            Some("unknown")
        );
    }
}
