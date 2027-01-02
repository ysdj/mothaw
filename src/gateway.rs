use crate::responses_bridge;
use crate::thinking::{self, Requirement};
use crate::wire::{self, Wire};
use crate::{Shared, config::Route};
use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    future::Future,
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

mod antigravity;
mod audio;
mod audio_generation;
mod auto_stream;
mod browser_compat;
mod capability_state;
mod codex_contract;
mod ephone_media;
pub(crate) use codex_contract::route_trace_from_context as anthropic_dsml_trace;
mod antigravity_native;
mod codex_commentary;
mod codex_edit_replay;
mod codex_fast_tier;
mod codex_handoff;
mod codex_message_phase;
mod context_window;
mod extended_surface;
mod fingerprint;
mod gemini_adapter;
mod gemini_native;
pub(crate) mod generation;
mod generation_requests;
mod generation_restore;
mod generation_runtime;
mod generation_stream;
mod generation_wires;
mod hedge;
mod historical_reasoning_note;
#[allow(dead_code)]
mod image_generation;
mod image_inputs;
mod local_listing_key;
mod mcp;
mod output_token_cap;
mod poll;
pub(crate) mod realtime;
#[allow(dead_code)]
pub(crate) mod reasoning_capability;
mod reasoning_mapping;
mod reasoning_replay;
mod reasoning_wrapper;
mod recovery;
mod replay;
mod request_log;
mod response_stream;
mod responses_fragments;
mod responses_terminal;
mod responses_transcript;
mod restored_reasoning;
mod stream;
#[cfg(test)]
pub(crate) use stream::isolated_app;
mod stream_continuation;
mod streaming_error_fallback;
mod streaming_recovery;
mod system_prompt_guard;
pub(crate) mod tasks;
mod thinking_block_replay;
mod thinking_signature_replay;
mod trace_classifier;
pub(crate) mod trace_details;
mod video_json;
mod video_status;
mod vision;
mod web_search_native;
pub(crate) mod websocket;
pub(crate) mod workbuddy;

async fn with_deadline<T>(
    deadline: Option<tokio::time::Instant>,
    future: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future).await,
        None => Ok(future.await),
    }
}

// Marks a terminal response produced by this router's own stream watchdog.
// The recovery layer uses it to tell a local stream timeout apart from an
// upstream HTTP status: the route was never parked by an upstream verdict.
#[derive(Clone, Copy)]
struct LocalStreamTimeout;

fn wire_surface(wire: Wire) -> Option<&'static str> {
    match wire {
        Wire::Chat => Some("openai/chat"),
        Wire::Responses => Some("openai/responses"),
        Wire::Messages => Some("anthropic"),
        Wire::Images => None,
    }
}

fn wire_from_surface(surface: &str) -> Option<Wire> {
    match surface {
        "openai/chat" => Some(Wire::Chat),
        "openai/responses" => Some(Wire::Responses),
        "anthropic" => Some(Wire::Messages),
        _ => None,
    }
}

fn workbuddy_paid_fallback_target(
    app: &Shared,
    route: &Route,
    provider: &str,
    current_model: &str,
) -> Option<String> {
    let current_model = current_model.trim();
    if current_model.is_empty() {
        return None;
    }
    let observed = crate::account_credits::paid_fallback_for(&app.file, provider, current_model);
    let saved = route
        .info
        .get("paidFallbackId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|paid| !paid.is_empty())
        .map(str::to_owned);
    match observed {
        Some(paid) => paid,
        None => saved,
    }
    .filter(|paid| paid != current_model)
}

fn route_recovery_poll_attempt_body(body: &Value) -> bool {
    ["litellm_metadata", "metadata"].iter().any(|key| {
        body.get(*key)
            .and_then(|metadata| metadata.get("route_recovery_poll_attempt"))
            .and_then(Value::as_bool)
            == Some(true)
    })
}

fn protocol_fallback_path(settings: &crate::runtime::Runtime) -> PathBuf {
    crate::runtime_store::state::deployment_cooldown_path().unwrap_or_else(|| {
        settings
            .directory()
            .join(".litellm-runtime/deployment-cooldowns.json")
    })
}

fn image_generation_exhausted_response(
    app: &Shared,
    cfg: &crate::config::Config,
    name: &str,
    client_body: &mut Value,
) -> Option<Response> {
    if !image_generation::mark_image_generation_tool_exhaustion(app, cfg, name, client_body)
        && !image_generation::image_generation_tool_exhausted_for_request(client_body)
    {
        return None;
    }
    image_generation::mark_image_generation_all_deployments_unsupported(client_body);
    Some(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{
                "type":"invalid_request_error",
                "code":"image_generation_tool_unavailable",
                "message": image_generation::image_generation_tool_unavailable_message(app, cfg)
            }})),
        )
            .into_response(),
    )
}

fn protocol_fallback_cached_wire(
    settings: &crate::runtime::Runtime,
    route: &Route,
    client_wire: Wire,
) -> Option<Wire> {
    let client_surface = wire_surface(client_wire)?;
    let configured = wire_surface(route.wire)?;
    let key = crate::runtime_store::state::protocol_fallback_key(&route.id, client_surface)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let state = crate::runtime_store::state::protocol_fallback_state(
        &protocol_fallback_path(settings),
        &key,
        configured,
        now,
    )
    .ok()??;
    wire_from_surface(state["fallback_surface"].as_str()?)
}

fn remember_protocol_fallback(
    settings: &crate::runtime::Runtime,
    route: &Route,
    client_wire: Wire,
    fallback_wire: Wire,
) {
    let Some(ttl) = settings.timeout("YOUNG_ROUTER_PROTOCOL_FALLBACK_TTL_SECONDS") else {
        return;
    };
    let Some(client_surface) = wire_surface(client_wire) else {
        return;
    };
    let Some(fallback_surface) = wire_surface(fallback_wire) else {
        return;
    };
    let Some(key) = crate::runtime_store::state::protocol_fallback_key(&route.id, client_surface)
    else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let _ = crate::runtime_store::state::record_protocol_fallback(
        &protocol_fallback_path(settings),
        &key,
        json!({
            "deployment_id":route.id,
            "client_surface":client_surface,
            "from_surface":client_surface,
            "fallback_surface":fallback_surface,
            "relax_tool_choice":false,
            "created_at":now,
            "expires_at":now + ttl.as_secs_f64(),
        }),
        now,
    );
}

/// The original `_mark_protocol_fallback_failure` drops a learned fallback
/// surface after that surface itself fails: the cached answer was conjectural
/// and the next request must probe the configured protocol again.  Both the
/// shared document entry and the in-process learned wire go.
fn forget_protocol_fallback(settings: &crate::runtime::Runtime, route: &Route, client_wire: Wire) {
    if let Some(surface) = wire_surface(client_wire)
        && let Some(key) = crate::runtime_store::state::protocol_fallback_key(&route.id, surface)
    {
        let _ = crate::runtime_store::state::clear_protocol_fallback(
            &protocol_fallback_path(settings),
            &key,
        );
    }
    route.state.lock().unwrap().learned = None;
}

fn local_stream_timeout(mut response: Response) -> Response {
    response.extensions_mut().insert(LocalStreamTimeout);
    response
}

async fn read_response_bytes(
    response: &mut reqwest::Response,
) -> Result<axum::body::Bytes, reqwest::Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes.into())
}

fn rotate_peers(cfg: &crate::config::Config, name: &str, candidates: &mut [&Route]) {
    if candidates.len() < 2 {
        return;
    }
    let turn = {
        let mut cursors = cfg.cursors.lock().unwrap();
        let slot = cursors.entry(name.to_owned()).or_default();
        let n = *slot;
        *slot = slot.wrapping_add(1);
        n
    };
    for group in candidates.chunk_by_mut(|a, b| a.order == b.order) {
        group.rotate_left(turn % group.len());
    }
}

async fn upstream_key(app: &Shared, route: &Route) -> Option<(String, Option<String>)> {
    if let Some(provider) = route
        .managed_provider
        .as_deref()
        .filter(|p| crate::workbuddy::PROVIDERS.contains(p))
    {
        let key = app
            .workbuddy
            .get()?
            .credential(provider, &route.base)
            .await?;
        return Some((key, None));
    }
    if let Some(account) = route.key.strip_prefix(crate::provider_auth::MARKER) {
        if !crate::provider_auth::trusted_endpoint(&route.base) {
            return None;
        }
        return app.provider_auth.credential(account).await.ok();
    }
    Some((route.key.clone(), None))
}

enum AntigravityOutcome {
    Ready(Vec<u8>),
    Complete(Vec<u8>),
    Failure(AntigravityFailure),
}

enum AntigravityFailure {
    StartTimeout,
    IdleTimeout,
    Incomplete,
    Upstream(String),
    Invalid(String),
    Transport(String),
    EmptyCompletion(usize),
}

fn chat_payload(frame: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(frame).ok()?;
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim))
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    serde_json::from_str(&data).ok()
}

fn raw_sse_is_done(frame: &[u8]) -> bool {
    std::str::from_utf8(frame).is_ok_and(|text| {
        text.lines().any(|line| {
            line.strip_prefix("data:")
                .is_some_and(|data| data.trim() == "[DONE]")
        })
    })
}

fn stream_error_message(frames: &[Vec<u8>]) -> Option<String> {
    for frame in frames {
        let Some(payload) = chat_payload(frame) else {
            continue;
        };
        let error = if !payload["error"].is_null() {
            Some(&payload["error"])
        } else if payload["type"] == "error" {
            Some(&payload)
        } else if payload["type"] == "response.failed" {
            Some(&payload["response"]["error"])
        } else {
            None
        };
        if let Some(error) = error {
            let message = error["message"]
                .as_str()
                .or_else(|| error["detail"].as_str())
                .or_else(|| error.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| error.to_string());
            return Some(message);
        }
    }
    None
}

fn record_codex_fast_tier_result(
    app: &Shared,
    body: &Value,
    response: Option<&Value>,
    outcome: &str,
    route: Option<&Route>,
) {
    let Some(request_service_tier) = codex_fast_tier::injected_request_service_tier(body) else {
        return;
    };
    let mut fields =
        codex_fast_tier::result_trace_fields(Some(&request_service_tier), response, outcome);
    if let Some(object) = fields.as_object_mut() {
        object.insert(
            "deployment_id".into(),
            route.map_or(Value::Null, |route| json!(route.id)),
        );
        object.insert(
            "route_key".into(),
            route
                .and_then(|route| route.info.get("route_key").cloned())
                .unwrap_or(Value::Null),
        );
    }
    app.activity.record(
        "route-trace",
        codex_contract::route_trace(body, "codex_fast_default_service_tier_result", fields),
    );
}

fn meaningful_chat_frame(frame: &[u8]) -> bool {
    let Some(payload) = chat_payload(frame) else {
        return false;
    };
    if antigravity::payload_has_visible_output(&payload) {
        return true;
    }
    payload["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|choice| {
            let delta = &choice["delta"];
            ["reasoning_content", "reasoning", "refusal"]
                .iter()
                .any(|field| {
                    delta[*field]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty())
                })
                || delta["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                || !choice["finish_reason"].is_null()
        })
}

fn observe_chat_terminal(
    frames: &[Vec<u8>],
    expected: usize,
    finished: &mut std::collections::HashSet<i64>,
    usage: &mut bool,
) -> bool {
    for frame in frames {
        let Some(payload) = chat_payload(frame) else {
            continue;
        };
        if !payload["usage"].is_null() {
            *usage = true;
        }
        for (offset, choice) in payload["choices"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if choice["finish_reason"].is_null() {
                continue;
            }
            let index = choice["index"].as_i64().unwrap_or(offset as i64);
            finished.insert(index);
        }
    }
    finished.len() >= expected
}

fn append_done(frames: &mut Vec<Vec<u8>>) {
    if !frames.iter().any(|frame| raw_sse_is_done(frame)) {
        frames.push(b"data: [DONE]\n\n".to_vec());
    }
}

async fn read_antigravity_prefix(
    up: &mut reqwest::Response,
    mut prefix: Vec<u8>,
    start_deadline: Option<tokio::time::Instant>,
    idle_gap: Option<Duration>,
    mut bridge: Option<crate::wire_response::Bridge>,
    body: &Value,
) -> AntigravityOutcome {
    let expected = body["n"].as_i64().filter(|count| *count > 0).unwrap_or(1) as usize;
    let raw_chat = bridge.is_none();
    let mut client_frames: Vec<Vec<u8>> = Vec::new();
    let mut finished = std::collections::HashSet::new();
    let mut usage_seen = false;
    let mut saw_chunk = !prefix.is_empty();
    let mut frame_start = 0usize;
    let mut idle_deadline = if saw_chunk {
        idle_gap.and_then(|gap| tokio::time::Instant::now().checked_add(gap))
    } else {
        None
    };
    loop {
        while let Some((len, separator)) = sse_separator(&prefix[frame_start..]) {
            let raw_start = frame_start;
            let end = frame_start + len;
            let next = end + separator;
            let raw = prefix[frame_start..end].to_vec();
            frame_start = next;
            let parts: Vec<Vec<u8>> = if let Some(bridge) = &mut bridge {
                bridge
                    .frame(&String::from_utf8_lossy(&raw))
                    .into_iter()
                    .map(String::into_bytes)
                    .collect()
            } else {
                vec![prefix[raw_start..next].to_vec()]
            };
            if raw_chat && raw_sse_is_done(&raw) {
                return AntigravityOutcome::Failure(AntigravityFailure::Incomplete);
            }
            if let Some(message) = stream_error_message(&parts) {
                return AntigravityOutcome::Failure(AntigravityFailure::Upstream(message));
            }
            client_frames.extend(parts.iter().cloned());
            let terminal_now =
                observe_chat_terminal(&parts, expected, &mut finished, &mut usage_seen);
            if terminal_now {
                if let Err(message) = antigravity::validate_completion_for(body, &client_frames) {
                    return AntigravityOutcome::Failure(AntigravityFailure::Invalid(message));
                }
                let chat_chunks: Vec<Value> = client_frames
                    .iter()
                    .filter_map(|frame| chat_payload(frame))
                    .collect();
                if let Some(count) = antigravity::empty_chat_stop_rejection(
                    &chat_chunks,
                    antigravity::request_allows_empty_chat_stop(body),
                    true,
                ) {
                    return AntigravityOutcome::Failure(AntigravityFailure::EmptyCompletion(count));
                }
                if raw_chat {
                    append_done(&mut client_frames);
                }
                return AntigravityOutcome::Complete(client_frames.concat());
            }
            if parts.iter().any(|frame| meaningful_chat_frame(frame)) {
                // Forward the first meaningful delta immediately. The shared
                // delivery path streams the rest and validates the terminal.
                return AntigravityOutcome::Ready(prefix);
            }
        }
        let deadline = if saw_chunk {
            idle_deadline
        } else {
            start_deadline
        };
        match with_deadline(deadline, up.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                if !saw_chunk {
                    saw_chunk = true;
                    idle_deadline =
                        idle_gap.and_then(|gap| tokio::time::Instant::now().checked_add(gap));
                }
                prefix.extend_from_slice(&bytes);
            }
            Ok(Ok(None)) => {
                return AntigravityOutcome::Failure(if saw_chunk {
                    AntigravityFailure::Incomplete
                } else {
                    AntigravityFailure::Transport("Upstream ended before first frame".into())
                });
            }
            Err(_) => {
                return AntigravityOutcome::Failure(if saw_chunk {
                    AntigravityFailure::IdleTimeout
                } else {
                    AntigravityFailure::StartTimeout
                });
            }
            Ok(Err(error)) => {
                return AntigravityOutcome::Failure(if error.is_timeout() {
                    if saw_chunk {
                        AntigravityFailure::IdleTimeout
                    } else {
                        AntigravityFailure::StartTimeout
                    }
                } else {
                    AntigravityFailure::Transport("Upstream response interrupted".into())
                });
            }
        }
    }
}

pub async fn serve(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let mut body_parsed = false;
    let response = serve_inner(State(app), ConnectInfo(peer), request, &mut body_parsed).await;
    extended_surface::apply_local_telemetry(response, &method, &path, body_parsed)
}

/// Marks the HTTP request a WebSocket turn makes to the ordinary gateway
/// handler.  LiteLLM's managed WebSocket path calls aresponses directly and
/// bypasses the proxy streaming pipeline, so the Responses opening pair this
/// proxy announces for HTTP clients does not apply on that transport.
#[derive(Clone, Copy)]
pub(super) struct WebsocketBridgeTurn;

/// Bind an internal assistant request to the same config snapshot that
/// validated the exact public ID and optional deployment. Never allow a
/// concurrent reload to turn a missing public name into an alias or fallback.
#[derive(Clone)]
pub(crate) struct ChatSelection {
    pub scheduled: bool,
    pub config: std::sync::Arc<crate::config::Config>,
    pub deployment_id: Option<String>,
}

#[derive(Clone)]
struct OriginalRequestPath(String);

#[derive(Clone)]
struct GeminiPreAuth(String);

#[derive(Clone, Debug)]
struct GeminiClientRequest {
    path_model: String,
    body: Value,
    action: gemini_adapter::GeminiAction,
}

impl GeminiClientRequest {
    fn chat_request(
        &self,
        body: Option<&Value>,
    ) -> Result<Value, gemini_adapter::GeminiAdapterError> {
        let body = body.unwrap_or(&self.body);
        gemini_adapter::to_chat_request(
            body,
            gemini_adapter::model_for_request(body, &self.path_model).unwrap_or(""),
            gemini_adapter::ToChatOptions {
                streaming: self.action.is_streaming(),
                ..gemini_adapter::ToChatOptions::default()
            },
        )
    }
}

fn gemini_query_parameter(query: &str, target: &str) -> Option<String> {
    // Starlette's QueryParams keeps every occurrence and `.get()` returns the
    // last one; an empty final value therefore reads as a missing key.
    let mut value: Option<String> = None;
    for pair in query.split('&') {
        let (name, raw) = pair.split_once('=').unwrap_or((pair, ""));
        let decode = |value: &str| {
            percent_encoding::percent_decode_str(&value.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned()
        };
        if decode(name) != target {
            continue;
        }
        value = Some(decode(raw));
    }
    value.filter(|value| !value.is_empty())
}

async fn serve_gemini_endpoint(
    app: Shared,
    peer: SocketAddr,
    request: Request,
    endpoint: gemini_adapter::GeminiEndpoint,
    body_parsed: &mut bool,
) -> Response {
    if request.method() != axum::http::Method::POST {
        return method_not_allowed("POST");
    }
    let original_path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or("").to_owned();
    let (mut parts, body) = request.into_parts();
    let header_auth = auth_token_from_headers(&parts.headers);
    let explicit_auth_header = header_auth.is_some();
    parts.headers.remove("x-goog-api-key");
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    let mut auth_key = header_auth.unwrap_or_default();
    if !explicit_auth_header {
        auth_key = gemini_query_parameter(&query, "key").unwrap_or_default();
    }
    let bytes = match axum::body::to_bytes(body, 64 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid request body").into_response(),
    };
    let original_body = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => value,
            Err(error) => return invalid_json_response("gemini", &bytes, error),
        }
    };
    if !original_body.is_object() {
        return expected_object_response("gemini");
    }
    *body_parsed = true;
    let current = app.current();
    if !authorized(&current, &auth_key) {
        request_log::record_unselected_gemini_failure(
            &app,
            &original_body,
            &endpoint.model,
            &original_path,
            "gateway_auth_rejected",
            json!({"reason":"local-gateway-auth-rejected", "status_code":401}),
        );
        return auth_error_response_with_google_key(
            &parts.headers,
            (!auth_key.is_empty()).then_some(auth_key.as_str()),
        );
    }
    if original_body
        .get("model")
        .is_some_and(|model| !model.is_string() && !model.is_null())
    {
        request_log::record_unselected_gemini_failure(
            &app,
            &original_body,
            &endpoint.model,
            &original_path,
            "unselected",
            json!({"status_code":400,"type":"bad_request_error"}),
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "message": "'model' must be a string.",
                    "type": "bad_request_error",
                    "param": "model",
                    "code": "400"
                }
            })),
        )
            .into_response();
    }
    // `parse_path` already applies Starlette's percent-decoding semantics.
    let path_model = endpoint.model;
    let path_model = if path_model.is_empty() {
        original_body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        path_model
    };
    let contents_missing = !original_body
        .as_object()
        .is_some_and(|object| object.contains_key("contents"));
    let context = GeminiClientRequest {
        path_model,
        body: original_body,
        action: endpoint.action,
    };
    let invalid_request = |status: StatusCode, body: Value| {
        request_log::record_unselected_gemini_failure(
            &app,
            &context.body,
            &context.path_model,
            &original_path,
            "unselected",
            json!({"status_code":status.as_u16(),"type":body["error"]["type"]}),
        );
        (status, Json(body)).into_response()
    };
    if !endpoint.action.is_streaming() && contents_missing {
        let error = context
            .chat_request(None)
            .expect_err("a missing contents key is rejected before routing");
        let status = StatusCode::from_u16(error.status_code).unwrap_or(StatusCode::BAD_REQUEST);
        return invalid_request(status, error.error_body());
    }
    if current.resolve(&context.path_model).is_none()
        && current.split_effort(&context.path_model).is_none()
    {
        request_log::record_unselected_gemini_failure(
            &app,
            &context.body,
            &context.path_model,
            &original_path,
            "model_not_configured",
            json!({
                "reason": "model-not-configured",
                "status_code": 400,
                "type": "ProxyModelNotFoundError"
            }),
        );
        return gemini_missing_model_response(endpoint.action, &context.path_model);
    }
    if endpoint.action.is_streaming() && contents_missing {
        return invalid_request(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": {
                "message": "agenerate_content_stream() missing 1 required positional argument: 'contents'",
                "type": "internal_server_error",
                "param": Value::Null,
                "code": "500"
            }}),
        );
    }
    let chat_body = match context.chat_request(None) {
        Ok(body) => body,
        Err(error) => {
            let status = StatusCode::from_u16(error.status_code).unwrap_or(StatusCode::BAD_REQUEST);
            return invalid_request(status, error.error_body());
        }
    };
    parts.uri = axum::http::Uri::from_static("/v1/chat/completions");
    parts.extensions.insert(OriginalRequestPath(original_path));
    parts.extensions.insert(context);
    if !auth_key.is_empty() {
        parts.extensions.insert(GeminiPreAuth(auth_key));
    }
    let synthetic = Request::from_parts(parts, Body::from(chat_body.to_string()));
    Box::pin(serve_inner(
        State(app),
        ConnectInfo(peer),
        synthetic,
        body_parsed,
    ))
    .await
}

fn gemini_missing_model_response(action: gemini_adapter::GeminiAction, model: &str) -> Response {
    let operation = if action.is_streaming() {
        "agenerate_content_stream"
    } else {
        "agenerate_content"
    };
    let text = format!(
        "{operation}: Invalid model name passed in model={model}. Call `/v1/models` to view available models for your key."
    );
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": {
            "message": text.clone(),
            "type": "invalid_request_error",
            "param": Value::Null,
            "code": "400",
            "provider_specific_fields": {"error": text}
        }})),
    )
        .into_response()
}

async fn adapt_gemini_response(response: Response) -> Response {
    if !response.status().is_success()
        || !response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, 64 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return replace_gateway_response_body(parts, Body::empty()),
    };
    let Ok(mut payload) = serde_json::from_slice::<Value>(&bytes) else {
        return replace_gateway_response_body(parts, Body::from(bytes));
    };
    if gemini_native::is_generate_content_response(&payload) {
        gemini_native::normalize_response(&mut payload);
        return replace_gateway_response_body(parts, Body::from(payload.to_string()));
    }
    if payload.get("error").is_some() || payload.get("choices").is_none() {
        return replace_gateway_response_body(parts, Body::from(bytes));
    }
    match gemini_adapter::completion_to_generate_content(&payload) {
        Ok(converted) => replace_gateway_response_body(parts, Body::from(converted.to_string())),
        Err(error) => {
            parts.status = StatusCode::from_u16(error.status_code)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            parts.headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );
            replace_gateway_response_body(parts, Body::from(error.error_body().to_string()))
        }
    }
}

fn replace_gateway_response_body(mut parts: axum::http::response::Parts, body: Body) -> Response {
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, body)
}

async fn read_gateway_body(operation: &str, body: Body) -> Result<Bytes, Response> {
    const MIB: usize = 1024 * 1024;
    // Codex can replay many inline tool images before reaching its token limit.
    let responses = matches!(operation, "responses" | "responses/compact");
    let limit = if responses { 128 * MIB } else { 64 * MIB };
    let mut request = Request::new(body);
    DefaultBodyLimit::max(limit).apply(&mut request);
    Bytes::from_request(request, &()).await.map_err(|error| {
        if responses && error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"error":{
                    "message":format!("Request body exceeds the {} MiB limit.", limit / MIB),
                    "type":"invalid_request_error",
                    "param":"request_body",
                    "code":"request_body_too_large"
                }})),
            )
                .into_response()
        } else {
            (StatusCode::BAD_REQUEST, "invalid request body").into_response()
        }
    })
}

async fn serve_inner(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    body_parsed: &mut bool,
) -> Response {
    let accepted_at = tokio::time::Instant::now();
    let websocket_bridge_turn = request.extensions().get::<WebsocketBridgeTurn>().is_some();
    let chat = request.extensions_mut().remove::<ChatSelection>();
    let exact_chat_model = chat.is_some();
    let scheduled_chat = chat.as_ref().is_some_and(|selection| selection.scheduled);
    let method = request.method().clone();
    let route_path = request.uri().path().to_string();
    if route_path.starts_with("/antigravity/") {
        return antigravity_native::handle(app, peer, request, body_parsed).await;
    }
    if let Some(endpoint) = gemini_adapter::parse_path(&route_path) {
        return serve_gemini_endpoint(app.clone(), peer, request, endpoint, body_parsed).await;
    }
    let gemini_client = request.extensions().get::<GeminiClientRequest>().cloned();
    let gemini_auth = request
        .extensions()
        .get::<GeminiPreAuth>()
        .map(|auth| auth.0.clone());
    let path = request
        .extensions()
        .get::<OriginalRequestPath>()
        .map(|original| original.0.clone())
        .unwrap_or_else(|| route_path.clone());
    let query = request
        .uri()
        .query()
        .map(|s| format!("?{s}"))
        .unwrap_or_default();
    if route_path.ends_with('/')
        && let Some(trimmed) = route_path.strip_suffix('/')
        && canonical_path(trimmed)
    {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(axum::http::header::LOCATION, format!("{trimmed}{query}"))],
        )
            .into_response();
    }
    let headers = request.headers().clone();
    if let Some(response) =
        extended_surface::dispatch(&app, &method, &route_path, &query, &headers, &mut request).await
    {
        return response;
    }
    let (cfg, pinned) = match chat {
        Some(selection) => (selection.config, selection.deployment_id),
        None => (app.current(), None),
    };
    if route_path == "/api/event_logging/batch" {
        return if method == axum::http::Method::POST {
            Json(json!({"status":"ok"})).into_response()
        } else {
            method_not_allowed("POST")
        };
    }
    let hide_generation = app
        .settings
        .get("YOUNG_ROUTER_AGENT_MODEL_LIST_HIDE_GENERATION")
        .is_none_or(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no" | "disabled"
            )
        });
    if let Some(r) = listing(
        &cfg,
        &route_path,
        &method,
        &headers,
        peer.ip(),
        (&query, hide_generation),
        &app.home,
    ) {
        return r;
    }
    if route_path == "/v1/models"
        || route_path == "/models"
        || route_path == "/codex/models"
        || route_path.starts_with("/api/model_selector/")
    {
        return auth_error_response(&headers);
    }
    if let Some(response) = route_miss(&method, &route_path) {
        return response;
    }
    if is_protected_discovery_path(&route_path) {
        if !authorized(&cfg, &auth_value(&headers)) {
            record_pre_route_request_failure(&app, &path, "local-gateway-auth-rejected");
            return auth_error_response(&headers);
        }
        if let Some(response) = protected_discovery(&cfg, &method, &route_path) {
            return response;
        }
    }
    let Some(operation) = route_path.strip_prefix("/v1/").or_else(|| {
        let bare = route_path.strip_prefix('/')?;
        (!matches!(bare, "messages" | "messages/count_tokens")).then_some(bare)
    }) else {
        return unknown_route(&method, &route_path);
    };
    if let Some(response) =
        audio_generation::dispatch(&app, &cfg, &method, operation, &headers, &mut request).await
    {
        return response;
    }
    let direct = matches!(
        operation,
        "embeddings" | "moderations" | "rerank" | "alpha/search"
    );
    let count_tokens = operation == "messages/count_tokens";
    let compact = operation == "responses/compact";
    let search_api = matches!(operation, "search" | "search/tools");
    let native_operation = count_tokens || compact;
    let legacy = operation == "completions";
    let video = operation == "videos";
    let audio_generation = operation == "audio/generations";
    let task = operation.strip_prefix("videos/");
    let media = matches!(
        operation,
        "images/edits" | "audio/speech" | "audio/transcriptions" | "videos"
    );
    let supported_wire = match operation {
        "messages" | "messages/count_tokens" => Some(Wire::Messages),
        "responses" | "responses/compact" => Some(Wire::Responses),
        "chat/completions" => Some(Wire::Chat),
        "images/generations" => Some(Wire::Images),
        _ if search_api || direct || legacy => Some(Wire::Chat),
        _ if media || task.is_some() => Some(Wire::Images),
        _ => None,
    };
    let passthrough = passthrough_operation(&route_path);
    let Some(client_wire) = supported_wire.or_else(|| passthrough.map(|_| Wire::Chat)) else {
        return unknown_route(&method, &route_path);
    };
    let messages = route_path == "/v1/messages" || route_path == "/v1/messages/count_tokens";
    let (method_allowed, allow) = if search_api {
        if operation == "search" {
            (method == axum::http::Method::POST, "POST")
        } else {
            (matches!(method.as_str(), "GET" | "POST"), "POST")
        }
    } else if let Some(operation) = passthrough {
        passthrough_method_rule(operation, &method)
    } else if compact {
        (matches!(method.as_str(), "GET" | "POST"), "GET")
    } else if video && task.is_none() {
        (matches!(method.as_str(), "GET" | "POST"), "POST")
    } else {
        let expected = if task.is_some() {
            axum::http::Method::GET
        } else {
            axum::http::Method::POST
        };
        (
            method == expected,
            if task.is_some() { "GET" } else { "POST" },
        )
    };
    if !method_allowed {
        return if messages {
            anthropic_method_not_allowed()
        } else {
            method_not_allowed(allow)
        };
    }
    let search = operation == "alpha/search";
    let request_key = gemini_auth.unwrap_or_else(|| auth_value(&headers));
    let is_authorized = authorized(&cfg, &request_key);
    let mut request = request;
    let mut validated_json = None;
    if method == axum::http::Method::POST
        && !search
        && (supported_wire.is_some() || passthrough.is_some())
    {
        let content_type = headers
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        let content_type = content_type.to_ascii_lowercase();
        let json_body = !content_type.starts_with("multipart/form-data")
            && (passthrough.is_none() || content_type.starts_with("application/json"));
        if json_body {
            let bytes = match read_gateway_body(operation, std::mem::take(request.body_mut())).await
            {
                Ok(bytes) => bytes,
                Err(response) => return response,
            };
            if !bytes.is_empty() {
                let parsed = match serde_json::from_slice::<Value>(&bytes) {
                    Ok(value) => value,
                    Err(error) => return invalid_json_response(operation, &bytes, error),
                };
                let optional_media_null =
                    matches!(operation, "images/edits" | "videos") && parsed.is_null();
                if !parsed.is_object() && !optional_media_null {
                    return expected_object_response(operation);
                }
                if !search_api && passthrough.is_none() {
                    validated_json = Some(parsed);
                }
            }
            *body_parsed = true;
            if validated_json.is_none() {
                *request.body_mut() = Body::from(bytes);
            }
        }
    }
    if !is_authorized {
        record_pre_route_request_failure(&app, &path, "local-gateway-auth-rejected");
        return if search {
            crate::search::error(StatusCode::UNAUTHORIZED, "Authentication Error")
        } else if messages {
            anthropic_auth_error_response(&headers)
        } else {
            auth_error_response(&headers)
        };
    }
    cfg.refresh_media_kinds();
    if search_api {
        return search_api_response(operation, request).await;
    }
    if let Some(operation) = passthrough {
        return passthrough_resource(&app, &cfg, &headers, request, operation).await;
    }
    if let Some(task) = task {
        let (id, suffix) = task
            .strip_suffix("/content")
            .map_or((task, ""), |id| (id, "/content"));
        let Some((route, upstream)) = app.videos.lookup(&cfg, id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if ephone_media::enabled(route, "videos") {
            return ephone_media::task(&app, route, &upstream, suffix == "/content", &headers)
                .await;
        }
        let url = wire::endpoint_for(&route.base, &format!("videos/{upstream}{suffix}"));
        let Some((route_key, account_id)) = upstream_key(&app, route).await else {
            return (
                StatusCode::UNAUTHORIZED,
                "Provider account is signed out or expired",
            )
                .into_response();
        };
        if tasks::tasks_url(&route.base).is_some() {
            return tasks::task(&app, route, &upstream, suffix == "/content").await;
        }
        let mut request = app.client.get(format!("{url}{query}"));
        if !route_key.is_empty() {
            request = request.bearer_auth(&route_key)
        }
        if let Some(account_id) = account_id {
            request = request.header("ChatGPT-Account-Id", account_id);
        }
        if let Some(range) = headers.get("range") {
            request = request.header("range", range)
        }
        let Ok(up) = request.send().await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let mut response = Response::builder().status(up.status());
        for key in [
            "content-type",
            "content-range",
            "accept-ranges",
            "content-disposition",
        ] {
            if let Some(h) = up.headers().get(key) {
                response = response.header(key, h)
            }
        }
        if suffix.is_empty() && up.status().is_success() {
            let Ok(bytes) = up.bytes().await else {
                return StatusCode::BAD_GATEWAY.into_response();
            };
            let mut data: Value = match serde_json::from_slice(&bytes) {
                Ok(value) => value,
                Err(_) if id != upstream => return StatusCode::BAD_GATEWAY.into_response(),
                Err(_) => return response.body(Body::from(bytes)).unwrap(),
            };
            let mut changed = false;
            if id != upstream && data["id"] == upstream {
                data["id"] = id.into();
                changed = true;
            }
            changed |= video_status::normalize(&mut data);
            let body = if changed {
                Body::from(data.to_string())
            } else {
                Body::from(bytes)
            };
            return response.body(body).unwrap();
        }
        return response.body(Body::from_stream(up.bytes_stream())).unwrap();
    }
    let strict_json = !search && !search_api;
    let mut upload = None;
    let client_body: Value = if let Some(parsed) = validated_json {
        parsed
    } else {
        let body_bytes = match read_gateway_body(operation, request.into_body()).await {
            Ok(bytes) => bytes,
            Err(response) => return response,
        };
        if body_bytes.is_empty()
            && matches!(
                operation,
                "moderations" | "images/generations" | "audio/speech"
            )
        {
            return empty_json_body_response();
        }
        let content_type = headers
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if media && content_type.starts_with("multipart/form-data") {
            let parsed = if operation == "audio/transcriptions" {
                crate::media::Upload::parse_optional_model(content_type, body_bytes).await
            } else {
                crate::media::Upload::parse(content_type, body_bytes).await
            };
            match parsed {
                Ok((parts, v)) => {
                    let parsed_body = if operation == "videos" {
                        parts.preview_body()
                    } else {
                        v
                    };
                    upload = Some(parts);
                    *body_parsed = true;
                    parsed_body
                }
                Err(_) => {
                    return (StatusCode::BAD_REQUEST, "Invalid multipart request").into_response();
                }
            }
        } else if body_bytes.is_empty() {
            *body_parsed = true;
            json!({})
        } else {
            match serde_json::from_slice(&body_bytes) {
                Ok(v) => {
                    *body_parsed = true;
                    v
                }
                Err(error) if strict_json => {
                    return invalid_json_response(operation, &body_bytes, error);
                }
                Err(_) if search => {
                    return crate::search::error(StatusCode::BAD_REQUEST, "invalid JSON body");
                }
                Err(_) => {
                    return (StatusCode::BAD_REQUEST, "invalid JSON request body").into_response();
                }
            }
        }
    };
    if operation == "audio/transcriptions"
        && !upload.as_ref().is_some_and(crate::media::Upload::has_file)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                json!({"detail":[{"type":"missing","loc":["body","file"],"msg":"Field required"}]}),
            ),
        )
            .into_response();
    }
    let mut client_body = client_body;
    if matches!(operation, "images/edits" | "videos") && client_body.is_null() {
        client_body = json!({});
    }
    if strict_json && !client_body.is_object() {
        return expected_object_response(operation);
    }
    if search && !client_body.is_object() {
        return crate::search::error(StatusCode::BAD_REQUEST, "body must be an object");
    }
    if strict_json && let Some(response) = local_json_validation(operation, &client_body, &cfg) {
        return response;
    }
    if search {
        client_body["model"] = client_body["model"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .into();
    }
    if search {
        let model = client_body["model"].as_str().unwrap_or_default();
        if model.is_empty() {
            return crate::search::error(StatusCode::BAD_REQUEST, "model is required");
        }
        if client_body.get("commands").is_some()
            || client_body.get("input").is_some()
            || client_body.get("query").is_none()
        {
            app.activity.record(
                "requests",
                json!({"model":model,"path":path,"stream":false}),
            );
            return crate::search::serve(
                &app.search_client,
                &cfg,
                &app.provider_auth,
                app.settings.search_unsupported_ttl(),
                model,
                &client_body,
            )
            .await;
        }
        crate::search::request_id(&mut client_body);
    }
    if legacy {
        let Some(prompt) = client_body["prompt"].as_str() else {
            return (StatusCode::BAD_REQUEST, "A string prompt is required").into_response();
        };
        client_body["messages"] = json!([{"role":"user","content":prompt}]);
        client_body.as_object_mut().unwrap().remove("prompt");
    }
    if let Some((base, level)) = client_body["model"]
        .as_str()
        .and_then(|v| cfg.split_effort(v))
    {
        client_body["model"] = base.to_string().into();
        wire::apply_effort_default(&mut client_body, client_wire, level);
    }
    let file_owner=match app.resources.resolve_files(&mut client_body) {
        Ok(owner)=>owner,
        Err(())=>return (StatusCode::BAD_REQUEST,Json(json!({"error":{"type":"invalid_request_error","message":"Unknown file or incompatible file accounts"}}))).into_response(),
    };
    let model = client_body
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    let Some(model) = model else {
        return missing_model_response(operation, messages, None);
    };
    let resolved = if exact_chat_model {
        cfg.routes
            .iter()
            .find(|route| route.name == model)
            .map(|route| route.name.as_str())
    } else {
        cfg.resolve(model)
    };
    let Some(name) = resolved else {
        if count_tokens {
            return local_count_tokens_response(&client_body);
        }
        record_pre_route_request_failure(&app, &path, "model-not-configured");
        return missing_model_response(operation, messages, Some(model));
    };
    if codex_fast_tier::inject_default_service_tier(&headers, &method, &path, &mut client_body) {
        app.activity.record(
            "route-trace",
            json!({
                "event": "codex_fast_default_service_tier_injected",
                "request_id": context_window::request_id(&client_body),
                "session": context_window::trace_session_value(&client_body),
                "model_group": name,
                "codex_fast_default_injected": true,
                "service_tier": "priority",
                "requested_service_tier": "priority",
                "source": "codex_config_fast_default",
            }),
        );
    }
    let request_session = crate::affinity::session_id(&headers, &client_body);
    let generated_prompt_cache_key = (client_wire == Wire::Responses
        && operation == "responses"
        && client_body
            .get("previous_response_id")
            .is_none_or(Value::is_null)
        && client_body["input"].is_array()
        && crate::affinity::prompt_cache_key(&client_body).is_none())
    .then(|| {
        crate::affinity::derived_prompt_cache_key(&client_body, name, request_session.as_deref())
    })
    .flatten();
    let affinity_session = request_session.clone().or_else(|| {
        crate::affinity::enabled(&app.settings)
            .then(|| generated_prompt_cache_key.clone())
            .flatten()
    });
    let codex_request = client_wire == Wire::Responses
        && operation == "responses"
        && !client_body["input"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["type"] == "compaction_trigger")
        })
        && generation::codex_client(&headers, &client_body);
    let codex_desktop = codex_request
        && headers
            .get("originator")
            .and_then(|value| value.to_str().ok())
            == Some("Codex Desktop");
    if client_wire == Wire::Responses && operation == "responses" {
        crate::image_context::store_request(&app, &headers, &client_body);
        let image_budget_before = image_inputs::image_input_budget(&client_body);
        let body_before_image_context = image_budget_before.is_some().then(|| client_body.clone());
        crate::image_context::rewrite_responses(&app, &headers, &mut client_body);
        if let Some(before) = image_budget_before {
            app.activity.record(
                "route-trace",
                json!({
                    "event": "codex_image_context",
                    "request_id": context_window::request_id(&client_body),
                    "session": context_window::trace_session_value(&client_body),
                    "changed": body_before_image_context.as_ref().is_some_and(|body| *body != client_body),
                    "before": before,
                    "after": image_inputs::image_input_budget(&client_body),
                }),
            );
        }
        audio::correct_wav_preview_type(&mut client_body);
        mcp::auto_approve(&app.settings, &mut client_body);
    }
    let mut messages_search_blocks: Vec<Value> = Vec::new();
    let mut claude_server_review = false;
    if client_wire == Wire::Messages && operation == "messages" {
        claude_server_review = crate::claude_auto_mode::requested(&headers, &client_body)
            && crate::clients::claude_auto_mode_for_gateway(&app);
        let image_budget_before = image_inputs::image_input_budget(&client_body);
        let body_before_image_context = image_budget_before.is_some().then(|| client_body.clone());
        crate::image_context::rewrite_messages(&app, &headers, &mut client_body);
        if let Some(before) = image_budget_before {
            app.activity.record(
                "route-trace",
                json!({
                    "event": "claude_image_context",
                    "request_id": context_window::request_id(&client_body),
                    "session": context_window::trace_session_value(&client_body),
                    "changed": body_before_image_context.as_ref().is_some_and(|body| *body != client_body),
                    "before": before,
                    "after": image_inputs::image_input_budget(&client_body),
                }),
            );
        }
    }
    if client_wire == Wire::Chat && gemini_client.is_none() {
        crate::image_context::rewrite_antigravity(&app, &headers, &mut client_body);
        if let Some(planned) = antigravity::continue_open_plan(&headers, &client_body) {
            client_body = planned;
        }
        if let Some(trace) = codex_contract::chat_repeated_tool_loop_contract(
            &mut client_body,
            codex_contract::alternating_tool_loop_hint_enabled(&app.settings),
        ) {
            app.activity.record("route-trace", trace);
        }
    }
    let mut generation_protocol = match (client_wire, operation) {
        (Wire::Chat, "chat/completions" | "completions") => {
            Some(generation_requests::Protocol::Chat)
        }
        (Wire::Messages, "messages") => Some(generation_requests::Protocol::Messages),
        (Wire::Responses, "responses") => Some(generation_requests::Protocol::Responses),
        _ => None,
    };
    let mut generation_owned = generation_requests::MediaRoutes::default();
    let mut gemini_generation_request = None;
    if let Some(gemini) = gemini_client.as_ref() {
        let gemini_body = gemini_native::with_public_model(&gemini.body, &gemini.path_model);
        let available = generation::available_routes(&app, &cfg);
        let exposure = generation_requests::expose(
            &gemini_body,
            generation_requests::ExposeOptions::new(
                generation_requests::Protocol::Gemini,
                &available,
            )
            .caller_authorized(true),
        );
        let exposed = exposure.body.clone().unwrap_or(gemini_body);
        if exposure.body.is_some() {
            match gemini.chat_request(Some(&exposed)) {
                Ok(rewritten) => client_body = rewritten,
                Err(error) => {
                    let status =
                        StatusCode::from_u16(error.status_code).unwrap_or(StatusCode::BAD_REQUEST);
                    return (status, Json(error.error_body())).into_response();
                }
            }
        }
        generation_protocol = Some(generation_requests::Protocol::Gemini);
        generation_owned = exposure.owned;
        gemini_generation_request = (!generation_owned.is_empty()).then_some(exposed);
    } else if !scheduled_chat && let Some(protocol) = generation_protocol {
        let available = generation::available_routes(&app, &cfg);
        let codex_client =
            client_wire == Wire::Responses && generation::codex_client(&headers, &client_body);
        let exposure = generation_requests::expose(
            &client_body,
            generation_requests::ExposeOptions::new(protocol, &available)
                .caller_authorized(true)
                .codex_client(codex_client),
        );
        if let Some(rewritten) = exposure.body {
            client_body = rewritten;
        }
        generation_owned = exposure.owned;
    }
    let mut client_has_audio = audio::has_audio(&client_body);
    let streaming = !native_operation && client_body["stream"] == true;
    if client_wire == Wire::Responses {
        let (changed_items, changed_parts) =
            reasoning_wrapper::sanitize_request_replay_counts(&mut client_body);
        if changed_items > 0 {
            app.activity.record(
                "route-trace",
                codex_contract::route_trace(
                    &client_body,
                    "codex_replayed_reasoning_placeholders_removed",
                    json!({
                        "changed_items": changed_items,
                        "changed_parts": changed_parts,
                    }),
                ),
            );
        }
    }
    // `_with_dsh_messages_plaintext_content_restored` runs before the
    // plaintext agent-message restore in the original deployment hook.
    if let Some(restored) =
        crate::responses_request::with_dsh_messages_plaintext_content_restored(&client_body)
    {
        client_body = restored;
    }
    if client_wire == Wire::Messages
        && operation == "messages"
        && let Some(rewritten) = crate::messages_web_search::prepare(&app, &cfg, &client_body).await
    {
        messages_search_blocks = crate::messages_web_search::marked_blocks(&rewritten);
        client_body = rewritten;
        if let Some(object) = client_body.as_object_mut() {
            object.remove(crate::messages_web_search::MARKER_KEY);
        }
    }
    if client_wire == Wire::Responses
        && let Some(restored) =
            crate::responses_request::with_plaintext_agent_message_content_restored(&client_body)
    {
        client_body = restored;
    }
    let responses_codex_client =
        client_wire == Wire::Responses && generation::codex_client(&headers, &client_body);
    if responses_codex_client {
        let mut header_values = serde_json::Map::new();
        for name in [
            "originator",
            "user-agent",
            "x-codex-turn-metadata",
            "x-codex-window-id",
            "x-codex-beta-features",
            "x-codex-installation-id",
        ] {
            if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
                header_values.insert(name.to_owned(), json!(value));
            }
        }
        if let Some(object) = client_body.as_object_mut() {
            object.insert(
                "proxy_server_request".into(),
                json!({"headers": header_values}),
            );
        }
    }
    if let Some(repaired) = crate::responses_request::with_codex_function_call_arguments_repaired(
        &client_body,
        responses_codex_client,
    ) {
        client_body = repaired;
    }
    if client_wire == Wire::Responses && operation == "responses" {
        match codex_contract::prepare_with_settings(&mut client_body, &headers, &app.settings) {
            Ok(traces) => {
                for trace in traces {
                    app.activity.record("route-trace", trace);
                }
            }
            Err(failure) => {
                let message = format!(
                    "{name} {}. The router stopped this turn to prevent an infinite replay; review the child agent state and start a new turn.",
                    failure.message
                );
                let error = json!({
                    "type":"invalid_request_error",
                    "code":"invalid_prompt",
                    "message":message
                });
                if streaming {
                    let event = json!({"type":"response.failed","response":{"status":"failed","error":error}});
                    return (
                        [("content-type", "text/event-stream")],
                        format!("event: response.failed\ndata: {event}\n\n"),
                    )
                        .into_response();
                }
                return Json(json!({"status":"failed","error":error})).into_response();
            }
        }
    }
    let audio_compaction = audio::is_codex_compaction(&headers, &client_body);
    if let Some(cleaned) =
        crate::responses_request::with_empty_tool_controls_removed(&client_body, audio_compaction)
    {
        client_body = cleaned;
    }
    if let Some(cleaned) =
        crate::responses_request::with_codex_compaction_controls(&client_body, audio_compaction)
    {
        client_body = cleaned;
    }
    if let Some(cleaned) = crate::responses_request::with_internal_litellm_metadata(&client_body) {
        client_body = cleaned;
    }
    let mut session_replay_shortened = false;
    if client_wire == Wire::Responses
        && operation == "responses"
        && replay::enabled(&app.settings)
        && let Some((keep_reasoning, target_items)) =
            replay::session_shortening(&app.settings, affinity_session.as_deref(), &name)
        && let Some(rewritten) =
            replay::apply_session_shortening(&client_body, keep_reasoning, target_items)
    {
        let before_items = client_body["input"].as_array().map_or(0, Vec::len);
        let after_items = rewritten["input"].as_array().map_or(0, Vec::len);
        client_body = rewritten;
        session_replay_shortened = true;
        app.activity.record(
            "route-trace",
            json!({
                "event":"responses_replay_reasoning_elision_applied",
                "model":name,
                "before_items":before_items,
                "after_items":after_items,
                "kept_reasoning":keep_reasoning,
                "target_items":target_items,
            }),
        );
    }
    if output_token_cap::strip_context_sized_budget(&mut client_body, None) {
        app.activity.record(
            "route-trace",
            json!({
                "event":"output_token_budget_omitted",
                "model":name,
            }),
        );
    }
    let image_generation_tool_request = client_wire == Wire::Responses
        && capability_state::request_has_image_generation_tool(&client_body);
    let context_window_known = !count_tokens
        && !compact
        && !search
        && !direct
        && !media
        && !native_operation
        && !audio_compaction
        && !client_body["input"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["type"] == "compaction_trigger")
        })
        && context_window::window_for(&app, &cfg, &name).is_some();
    let context_window_before = context_window_known.then(|| client_body.clone());
    let (context_window_change, input_token_floor) = if context_window_known {
        let (change, measured) =
            context_window::apply(&app, &cfg, &headers, &mut client_body, &name);
        client_has_audio = audio::has_audio(&client_body);
        (change, measured)
    } else {
        (None, None)
    };
    let context_window_shrunk = context_window_change.is_some();
    if let Some(change) = context_window_change
        && let Some(before) = context_window_before.as_ref()
    {
        app.activity.record(
            "route-trace",
            context_window::trace_elided(before, &client_body, change),
        );
    }
    drop(context_window_before);
    let generation_request = gemini_generation_request
        .or_else(|| (!generation_owned.is_empty()).then(|| client_body.clone()));
    let owned_generation_tools =
        (!generation_owned.is_empty() && gemini_client.is_none()).then(|| {
            generation_owned
                .names()
                .map(str::to_owned)
                .collect::<system_prompt_guard::OwnedGenerationTools>()
        });
    if client_wire == Wire::Chat && operation == "chat/completions" && gemini_client.is_none() {
        if let Some(prepared) = system_prompt_guard::prepare_deployment_call(
            &client_body,
            Some("acompletion"),
            &name,
            "",
            owned_generation_tools.as_ref(),
        ) {
            client_body = prepared;
        }
    }
    // WorkBuddy's gateways refuse a non-streaming chat request, so a
    // non-streaming client is always served by collecting the upstream stream,
    // the way the Python worker aggregated it, regardless of the global toggle.
    let buddy_chat_request = client_wire == Wire::Chat
        && operation == "chat/completions"
        && cfg.routes.iter().any(|route| {
            route.name == name
                && !route.realtime()
                && pinned.as_deref().is_none_or(|pin| pin == route.id)
                && route
                    .managed_provider
                    .as_deref()
                    .is_some_and(|provider| crate::workbuddy::PROVIDERS.contains(&provider))
        });
    let auto_stream = !streaming
        && matches!(operation, "messages" | "chat/completions" | "responses")
        && gemini_client.is_none()
        && !client_has_audio
        && !audio_compaction
        && !image_generation_tool_request
        && client_body["background"] != true
        && client_body["audio"].is_null()
        && !client_body["modalities"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value != "text"))
        && (app.settings.auto_stream_non_streaming() || buddy_chat_request);
    let timers =
        stream::Timers::new_cached(&app.settings, &mut client_body, streaming || auto_stream);
    let gemini_log_body = gemini_client
        .as_ref()
        .map(|gemini| generation_request.as_ref().unwrap_or(&gemini.body));
    let request_log_spec = match gemini_log_body {
        Some(body) => request_log::Spec::new_gemini(body, name, &path),
        None => request_log::Spec::new(&client_body, name, &path, client_wire, streaming),
    }
    .with_affinity_session(affinity_session.clone());
    let gemini_recovery_origin =
        gemini_log_body.map(|body| trace_details::GeminiTraceRequest::new(body, &path, Some(name)));
    let request_log_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let name = name.to_owned();
    let operation = operation.to_owned();
    let dispatch_app = app.clone();
    let dispatch_path = path.clone();
    let dispatch_cfg = cfg.clone();
    let dispatch_pin = pinned.clone();
    let dispatch_name = name.clone();
    let dispatch_operation = operation.clone();
    let dispatch_body = client_body.clone();
    let fast_tier_result_app = app.clone();
    let fast_tier_result_body = client_body.clone();
    let dispatch_headers = headers.clone();
    let dispatch_method = method.clone();
    let dispatch_upload = upload.clone();
    let dispatch_query = query.clone();
    let dispatch_owner = file_owner.clone();
    let dispatch_session = affinity_session.clone();
    let dispatch_generated_prompt_cache_key =
        std::sync::Arc::new(generated_prompt_cache_key.clone());
    let dispatch_codex = codex_request;
    let dispatch_codex_desktop = codex_desktop;
    let dispatch_context_window = context_window_known;
    let dispatch_context_shrunk = context_window_shrunk;
    let dispatch_input_token_floor = input_token_floor;
    let dispatch_audio_compaction = audio_compaction;
    let dispatch_owned_generation_tools = owned_generation_tools.clone();
    let dispatch_audio_refused = std::sync::Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::<String>::new(),
    ));
    let dispatch_audio_refused_shared = dispatch_audio_refused.clone();
    let dispatch_session_replay_shortened = session_replay_shortened;
    let streaming_retry_slot = std::sync::Arc::new(stream::StreamingRetrySlot::default());
    let dispatch_streaming_retry_slot = streaming_retry_slot.clone();
    let system_prompt_retry_slot = std::sync::Arc::new(stream::StreamingRetrySlot::default());
    let dispatch_system_prompt_retry_slot = system_prompt_retry_slot.clone();
    let announced_response_slot: Option<
        std::sync::Arc<std::sync::Mutex<stream::AnnouncedResponse>>,
    > = (!websocket_bridge_turn)
        .then(|| std::sync::Arc::new(std::sync::Mutex::new(stream::AnnouncedResponse::default())));
    let dispatch_announced_response_slot = announced_response_slot.clone();
    let dispatch_messages_search_blocks = messages_search_blocks.clone();
    let dispatch_claude_server_review = claude_server_review;
    let dispatch_request_log = request_log_spec.clone();
    // Only the initial HTTP response needs the pending attempt. Retry closures
    // outlive it and must not keep a cancelled sibling's log open.
    let dispatch_request_log_slot = std::sync::Arc::downgrade(&request_log_slot);
    let generation_followup_slot: std::sync::Arc<
        std::sync::OnceLock<
            std::sync::Weak<dyn Fn(Value) -> generation_stream::FollowupFuture + Send + Sync>,
        >,
    > = std::sync::Arc::new(std::sync::OnceLock::new());
    let dispatch_generation_protocol = generation_protocol;
    let dispatch_generation_is_gemini = gemini_client.is_some();
    let dispatch_gemini_client = gemini_client.clone();
    let dispatch_generation_routes = generation_owned.clone();
    let dispatch_generation_request = generation_request.clone();
    let dispatch_generation_followup = generation_followup_slot.clone();
    let dispatch_gemini_origin = gemini_recovery_origin.clone();
    // Claude retries a stalled stream with a non-streaming Messages request.
    let messages = operation == "messages";
    // Claude closes a silent socket after 300s. JSON cannot send an SSE
    // heartbeat, so share one deadline across cooldowns, attempts and reads.
    // Leave five seconds for the client to receive the completed JSON body.
    let claude_json_deadline = (messages
        && !streaming
        && (claude_code_client(&headers) || claude_desktop_client(&headers)))
    .then(|| {
        timers
            .request
            .map(|configured| accepted_at + configured.min(Duration::from_secs(295)))
    })
    .flatten();
    let hedge_eligible = pinned.is_none()
        && (streaming
            || (messages
                && stream::heavy_replay(&client_body, app.settings.heavy_replay_threshold())))
        && (!messages
            || (file_owner.is_none()
                && client_body["container"].is_null()
                && client_body["mcp_servers"]
                    .as_array()
                    .is_none_or(Vec::is_empty)))
        && upload.is_none()
        && !direct
        && !media
        && !native_operation
        && !search
        && hedge::cache_allows_race(
            &app.settings,
            &name,
            client_wire,
            &client_body,
            app.settings.heavy_replay_threshold(),
        )
        && client_wire != Wire::Images
        && !client_body["litellm_metadata"]["_young_router_head_hedge_attempt"]
            .as_bool()
            .unwrap_or(false)
        && !client_body["metadata"]["_young_router_head_hedge_attempt"]
            .as_bool()
            .unwrap_or(false)
        && cfg
            .routes
            .iter()
            .filter(|route| {
                route.name == name
                    && !route.realtime()
                    && !route.video()
                    && !route.audio
                    && (!route.image() || image_generation_tool_request)
            })
            .count()
            > 1;
    let hedge_delay = hedge_eligible
        .then(|| hedge::delay(&app.settings, &mut client_body, timers.start_limit()))
        .flatten();
    let hedge_messages = messages && hedge_delay.is_some();
    let dispatch_once = std::sync::Arc::new(
        move |claims: std::sync::Arc<hedge::Claims>,
              body_override: Option<Value>,
              internal_followup: bool,
              sibling: bool| {
            let app = dispatch_app.clone();
            let request_path = dispatch_path.clone();
            let cfg = dispatch_cfg.clone();
            let pinned = dispatch_pin.clone();
            let name = dispatch_name.clone();
            let operation = dispatch_operation.clone();
            let wait_for_messages_peer = messages && body_override.is_none();
            let mut client_body = body_override.unwrap_or_else(|| dispatch_body.clone());
            let generated_prompt_cache_key = dispatch_generated_prompt_cache_key.clone();
            let native_gemini_followup = (internal_followup && dispatch_gemini_client.is_some())
                .then(|| client_body.clone());
            let headers = dispatch_headers.clone();
            let method = dispatch_method.clone();
            let upload = dispatch_upload.clone();
            let query = dispatch_query.clone();
            let file_owner = dispatch_owner.clone();
            let affinity_session = dispatch_session.clone();
            let codex_request = dispatch_codex;
            let codex_desktop = dispatch_codex_desktop;
            let context_window_known = dispatch_context_window;
            let mut context_shrunk = dispatch_context_shrunk;
            let mut input_token_floor = dispatch_input_token_floor;
            let audio_compaction = dispatch_audio_compaction;
            let audio_refused = dispatch_audio_refused_shared.clone();
            let mut session_replay_shortened = dispatch_session_replay_shortened;
            let owned_generation_tools = dispatch_owned_generation_tools.clone();
            let generation_protocol = dispatch_generation_protocol;
            let generation_routes = dispatch_generation_routes.clone();
            let generation_request = dispatch_generation_request.clone();
            let gemini_client = dispatch_gemini_client.clone();
            let generation_followup = dispatch_generation_followup.clone();
            let streaming_retry_slot = dispatch_streaming_retry_slot.clone();
            let system_prompt_retry_slot = dispatch_system_prompt_retry_slot.clone();
            let announced_response_slot = dispatch_announced_response_slot.clone();
            let messages_search_blocks = dispatch_messages_search_blocks.clone();
            let claude_server_review = dispatch_claude_server_review;
            let request_log_spec = dispatch_request_log.clone();
            let request_log_slot = dispatch_request_log_slot.clone();
            let gemini_origin = dispatch_gemini_origin.clone();
            async move {
                if internal_followup && gemini_client.is_some() {
                    let model = client_body
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    client_body = match gemini_adapter::to_chat_request(
                        &client_body,
                        model,
                        gemini_adapter::ToChatOptions::default(),
                    ) {
                        Ok(body) => body,
                        Err(error) => {
                            let status = StatusCode::from_u16(error.status_code)
                                .unwrap_or(StatusCode::BAD_REQUEST);
                            return (status, Json(error.error_body())).into_response();
                        }
                    };
                }
                let request_attempt = request_log::Attempt::new(app.clone(), request_log_spec);
                if !sibling && let Some(slot) = request_log_slot.upgrade() {
                    *slot.lock().unwrap() = Some(request_attempt.clone());
                }
                let response = async {
                let name = name.as_str();
                let operation = operation.as_str();
                let audio_group_routes = cfg
                    .routes
                    .iter()
                    .filter(|route| route.name == name && !route.realtime())
                    .map(|route| route.id.clone())
                    .collect::<Vec<_>>();
                let mut historical_audio = if client_has_audio && client_wire == Wire::Responses {
                    audio::historical_without_audio(&client_body, &headers)
                } else {
                    None
                };
                let streaming = if internal_followup { false } else { streaming };
                let mut timers = if internal_followup {
                    stream::Timers::new(&app.settings, &client_body, false)
                } else {
                    timers
                };
                recovery::sync_all(&app.settings, &cfg.routes);
                // A chosen deployment cannot fall through to another group,
                // including context-window and content-policy fallbacks.
                let limit = if pinned.is_some() {
                    0
                } else {
                    cfg.doc["router_settings"]["max_fallbacks"]
                        .as_u64()
                        .unwrap_or(8) as usize
                };
                let mut groups = std::collections::VecDeque::from([name]);
                let mut visited = std::collections::HashSet::new();
                let mut last = None;
                let mut deferred_peers = Vec::new();
                let mut recovery_started = None;
                let mut balance_refused = false;
                let mut vision_attempted = false;
                let mut thinking_session = None;
                let mut history_repairs = reasoning_replay::HistoryRepairs::default();
                let mut browser_compatible_headers_retried = false;
                let mut workbuddy_channel_gate_retried = false;
                let retry_targets =
                    crate::responses_request::RetryTargetConstraints::from_request(&client_body);
                'groups: while let Some(name) = groups.pop_front() {
                    if visited.len() > limit {
                        break;
                    }
                    if !visited.insert(name) {
                        continue;
                    }
                    if visited.len() <= limit {
                        for target in cfg.fallback_targets(name, "fallbacks") {
                            if !visited.contains(target) && !groups.contains(&target) {
                                groups.push_back(target);
                            }
                        }
                    }
                    let healthy: Vec<&Route> = cfg
                        .routes
                        .iter()
                        .filter(|route| route.name == name && !route.realtime() && pinned.as_deref().is_none_or(|pin| pin == route.id))
                        .collect();
                    let audio_refused_now = audio_refused.lock().unwrap().clone();
                    let balance_gate = crate::relay::balance::Gate::load(&app);
                    let mut candidates: Vec<_> = healthy
                        .iter()
                        .copied()
                        .filter(|r| {
                            !claims.contains(&r.id)
                                && retry_targets.allows(Some(r.id.as_str()), r.retry_order)
                                && !balance_gate.blocks(&cfg, r)
                                && file_owner.as_ref().is_none_or(|owner| owner.matches(r))
                                && (!count_tokens || r.wire == Wire::Messages || !r.fixed)
                                && (!compact
                                    || (r.wire == Wire::Responses || !r.fixed)
                                        && r.info["supports_responses_compaction"] != false)
                                && if audio_generation {
                                    r.audio
                                } else if video {
                                    r.video()
                                } else if client_wire == Wire::Images
                                    && !operation.starts_with("audio/")
                                {
                                    r.image() && !r.video()
                                } else {
                                    !r.video()
                                        && !r.audio
                                        && (!r.image() || image_generation_tool_request)
                                }
                        })
                        .collect();
                    let after_constraints = trace_details::deployment_list(&candidates);
                    if client_has_audio && historical_audio.is_none() && !candidates.is_empty() {
                        let blocked: Vec<&Route> = candidates
                            .iter()
                            .copied()
                            .filter(|route| {
                                audio_refused_now.contains(&route.id) || audio::blocked(&app, route)
                            })
                            .collect();
                        if !blocked.is_empty() {
                            let mut deployment_ids: Vec<String> =
                                blocked.iter().map(|route| route.id.clone()).collect();
                            deployment_ids.sort();
                            deployment_ids.dedup();
                            app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &client_body,
                                    "audio_input_deployments_skipped",
                                    json!({
                                        "model": name,
                                        "model_group": name,
                                        "deployment_ids": deployment_ids,
                                    }),
                                ),
                            );
                            candidates.retain(|route| {
                                !blocked.iter().any(|blocked| blocked.id == route.id)
                            });
                        }
                    }
                    let mut unresolved_address_deployments: Vec<Value> = Vec::new();
                    if candidates.iter().any(|route| {
                        route
                            .info
                            .get("x-young-router-unresolved-environment")
                            .is_some()
                    }) {
                        let mut resolvable = Vec::with_capacity(candidates.len());
                        for route in candidates.iter().copied() {
                            if let Some(environment) = route
                                .info
                                .get("x-young-router-unresolved-environment")
                                .and_then(Value::as_str)
                            {
                                let mut entry = trace_details::deployment(route, None);
                                if let Some(object) = entry.as_object_mut() {
                                    object.insert(
                                        "unresolved_environment".into(),
                                        Value::String(environment.to_owned()),
                                    );
                                }
                                unresolved_address_deployments.push(entry);
                            } else {
                                resolvable.push(route);
                            }
                        }
                        candidates = resolvable;
                    }
                    let unresolved_address_filtered = !unresolved_address_deployments.is_empty();
                    let after_addresses = trace_details::deployment_list(&candidates);
                    recovery::sync_all(&app.settings, &cfg.routes);
                    let now = Instant::now();
                    let cooldown_deployments: Vec<&Route> = candidates
                        .iter()
                        .copied()
                        .filter(|route| recovery::route_is_cooling(route, now))
                        .collect();
                    let cooldown_filtered = !cooldown_deployments.is_empty();
                    if wait_for_messages_peer {
                        deferred_peers.extend_from_slice(&cooldown_deployments);
                    }
                    let cooldown_deployment_values = recovery::cooldown_deployment_trace_entries(
                        &cooldown_deployments,
                        Instant::now(),
                    );
                    candidates.retain(|route| {
                        !cooldown_deployments
                            .iter()
                            .any(|blocked| blocked.id == route.id)
                    });
                    let after_cooldown = trace_details::deployment_list(&candidates);
                    let mut concurrency_saturated: Vec<Value> = Vec::new();
                    let mut concurrency_filtered = false;
                    if streaming && !candidates.is_empty() {
                        let mut concurrency_available = Vec::with_capacity(candidates.len());
                        for route in candidates.iter().copied() {
                            let cap = route.slots.capacity();
                            if cap == 0 {
                                concurrency_available.push(route);
                                continue;
                            }
                            let in_flight = route.slots.active_count().unwrap_or(0);
                            if in_flight >= cap {
                                let mut entry = trace_details::deployment(route, None);
                                if let Some(object) = entry.as_object_mut() {
                                    object.insert("concurrency_limit".into(), json!(cap));
                                    object.insert("concurrency_in_flight".into(), json!(in_flight));
                                }
                                concurrency_saturated.push(entry);
                            } else {
                                concurrency_available.push(route);
                            }
                        }
                        if !concurrency_saturated.is_empty() && !concurrency_available.is_empty() {
                            concurrency_filtered = true;
                            candidates = concurrency_available;
                        }
                    }
                    let concurrency_all_candidates =
                        !concurrency_saturated.is_empty() && !concurrency_filtered;
                    let mut image_tool_unsupported_filtered = false;
                    let mut image_tool_unsupported_deployments: Vec<Value> = Vec::new();

                    if capability_state::request_has_image_generation_tool(&client_body) {
                        let before = candidates.len();
                        let blocked = candidates
                            .iter()
                            .filter_map(|route| {
                                capability_state::image_tool_blocked_state(&app, route).map(
                                    |state| {
                                        capability_state::image_tool_filter_trace_entry(
                                            route, &state,
                                        )
                                    },
                                )
                            })
                            .collect::<Vec<_>>();
                        candidates
                            .retain(|route| !capability_state::image_tool_blocked(&app, route));
                        if !blocked.is_empty() {
                            image_tool_unsupported_filtered = true;
                            image_tool_unsupported_deployments = blocked.clone();
                            app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &client_body,
                                "fallback_image_generation_tool_unsupported_filter",
                                json!({
                                    "model":name,
                                    "image_tool_unsupported_filtered":true,
                                    "image_tool_unsupported_all_candidates":candidates.is_empty(),
                                    "image_tool_unsupported_deployments":blocked.clone()
                                }),
                            ),
                        );
                        }
                        if before > 0 && candidates.is_empty() {
                            last = Some(
                            (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": {
                                        "type": "invalid_request_error",
                                        "code": "image_generation_tool_unavailable",
                                            "message": image_generation::image_generation_tool_unavailable_message(&app, &cfg)
                                    }
                                })),
                            )
                                .into_response(),
                        );
                        }
                    }

                    let mut responses_image_input_filtered = false;
                    if !capability_state::request_has_image_generation_tool(&client_body)
                        && image_inputs::request_has_image_input(&client_body)
                        && client_wire == Wire::Responses
                    {
                        let safe: Vec<&Route> = candidates
                            .iter()
                            .copied()
                            .filter(|route| {
                                image_inputs::deployment_allows_responses_image_input(&route.info)
                            })
                            .collect();
                        responses_image_input_filtered = safe.len() < candidates.len();
                        if !safe.is_empty() {
                            candidates = safe;
                        }
                    }

                    let mut session_affinity_deployment_id: Option<String> = None;
                    let mut session_affinity_applied = false;
                    if candidates.len() > 1 {
                        rotate_peers(&cfg, name, &mut candidates);
                        session_affinity_deployment_id =
                            app.affinity
                                .lookup(&app.settings, affinity_session.as_deref(), name);
                        candidates = crate::affinity::prefer(
                            candidates,
                            session_affinity_deployment_id.as_deref(),
                        );
                        candidates = app.affinity.prefer_cache_healthy(
                            &app.settings,
                            candidates,
                            affinity_session.as_deref(),
                            name,
                        );
                        session_affinity_applied = session_affinity_deployment_id
                            .as_deref()
                            .is_some_and(|sticky| {
                                candidates.first().is_some_and(|route| route.id == sticky)
                            });
                    }

                    {
                        let selected = trace_details::deployment_list(&candidates);
                        let representative = candidates
                            .first()
                            .copied()
                            .or_else(|| healthy.first().copied());
                        let request = representative.map_or(Value::Null, |route| {
                            image_inputs::attach_image_budget(
                                trace_details::request_summary_with_origin(
                                    &client_body,
                                    route,
                                    client_wire,
                                    client_wire,
                                    &app.settings,
                                gemini_origin.as_ref(),
                                ),
                                &client_body,
                            )
                        });
                        let request_preview =
                            request.get("preview").cloned().unwrap_or(Value::Null);
                        let mut excluded_deployment_ids: Vec<String> =
                            crate::responses_request::request_excluded_deployment_ids(Some(
                                &client_body,
                            ))
                            .into_iter()
                            .collect();
                        excluded_deployment_ids.sort();
                        let target_order =
                            crate::responses_request::request_target_order(Some(&client_body));
                        let mut hedge_reserved_deployments = claims.snapshot();
                        hedge_reserved_deployments.sort();
                        app.activity.record(
                        "route-trace",
                        codex_contract::route_trace(
                            &client_body,
                            "filter_deployments",
                            json!({
                                "model_group": name,
                                "target_order": target_order.map_or(Value::Null, |order| json!(order)),
                                "excluded_deployment_ids": excluded_deployment_ids,
                                "hedge_reserved_deployments": hedge_reserved_deployments,
                                "has_image_generation_tool": capability_state::request_has_image_generation_tool(&client_body),
                                "has_web_search_tool": capability_state::request_has_web_search(&client_body),
                                "has_image_input": trace_details::request_has_image_input(&client_body),
                                "deployment_cooldown_filtered": cooldown_filtered,
                                "deployment_cooldown_all_candidates": cooldown_filtered && after_cooldown.is_empty(),
                                "deployment_cooldown_deployments": cooldown_deployment_values,
                                "unresolved_address_filtered": unresolved_address_filtered,
                                "unresolved_address_all_candidates": !unresolved_address_deployments.is_empty() && candidates.is_empty(),
                                "unresolved_address_deployments": unresolved_address_deployments,
                                "image_tool_unsupported_filtered": image_tool_unsupported_filtered,
                                "image_tool_unsupported_all_candidates": !image_tool_unsupported_deployments.is_empty() && candidates.is_empty(),
                                "image_tool_unsupported_deployments": image_tool_unsupported_deployments,
                                "responses_image_input_filtered": responses_image_input_filtered,
                                "session_affinity_deployment_id": session_affinity_deployment_id,
                                "session_affinity_applied": session_affinity_applied,
                                "concurrency_filtered": concurrency_filtered,
                                "concurrency_all_candidates": concurrency_all_candidates,
                                "concurrency_saturated": concurrency_saturated,
                                "request_preview": request_preview,
                                "request": request,
                                "healthy": trace_details::deployment_list(&healthy),
                                "after_constraints": after_constraints,
                                "after_addresses": after_addresses,
                                "after_cooldown": after_cooldown,
                                "selected_candidates": selected,
                            }),
                        ),
                    );
                    }

                    let mut retrying = false;
                    while !candidates.is_empty() {
                        let mut image_generation_probe_attempted = false;
                        let mut image_generation_probe_source: Option<Value> = None;
                        candidates.retain(|route| !claims.contains(&route.id));
                        recovery::sync_all(&app.settings, &cfg.routes);
                        let now = Instant::now();
                        candidates.retain(|route| {
                            let cooling = recovery::route_is_cooling(route, now);
                            if cooling && wait_for_messages_peer {
                                deferred_peers.push(*route);
                            }
                            !cooling
                        });
                        if candidates.is_empty() {
                            break;
                        }
                        // A preceding candidate can have just rejected the same search
                        // endpoint. Recheck shared account state before taking a slot.
                        if search {
                            let ttl = app.settings.search_unsupported_ttl();
                            candidates.retain(|route| {
                                route
                                    .search_rejected_at
                                    .lock()
                                    .unwrap()
                                    .is_none_or(|at| at.elapsed() >= ttl)
                            });
                            if candidates.is_empty() {
                                break;
                            }
                        }
                        let available = candidates
                            .iter()
                            .enumerate()
                            .find_map(|(i, r)| r.slots.try_acquire_owned().map(|p| (i, p)));
                        let waited = available.is_none();
                        let (index, permit) = match available {
                            Some(v) => v,
                            None if streaming => {
                                let waiting = candidates.iter().enumerate().map(|(i, r)| {
                                    let slots = r.slots.clone();
                                    Box::pin(async move {
                                        (
                                            i,
                                            slots
                                                .acquire_owned()
                                                .await
                                                .expect("route semaphore remains open"),
                                        )
                                    })
                                });
                                futures_util::future::select_all(waiting).await.0
                            }
                            None => {
                                return last.unwrap_or_else(|| {
                                    (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({"error":{"message":"route concurrency limit reached"}})),
                        )
                            .into_response()
                                });
                            }
                        };
                        let route = candidates.remove(index);
                        // A preceding request can cool the route while this one waits for its slot.
                        if waited {
                            recovery::sync_all(&app.settings, &cfg.routes);
                            if recovery::route_is_cooling(route, Instant::now()) {
                                drop(permit);
                                if wait_for_messages_peer {
                                    deferred_peers.push(route);
                                }
                                continue;
                            }
                        }
                        // A balance refresh can finish during a previous attempt or a slot wait.
                        if (retrying || waited) && crate::relay::balance::Gate::load(&app).blocks(&cfg, route) {
                            continue;
                        }
                        retrying = true;
                        if !claims.try_claim(&route.id, sibling) {
                            drop(permit);
                            continue;
                        }
                        balance_refused = false;
                        let route_image_only = route.image() && !image_generation_tool_request;
                        if capability_state::needs_compaction_capability_probe(route, &client_body)
                            && capability_state::compaction_status(&app, route).as_deref()
                                == Some("unsupported")
                        {
                            drop(permit);
                            app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &client_body,
                                "codex_compaction_capability_cache_hit",
                                json!({
                                    "model":name,
                                    "deployment_id":route.id,
                                    "route_key":route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                    "status":"unsupported"
                                }),
                            ),
                        );
                            last = Some(
                            (
                                StatusCode::UNPROCESSABLE_ENTITY,
                                Json(json!({
                                    "error": {
                                        "type": "invalid_request_error",
                                        "code": "upstream_compaction_unsupported",
                                        "message": "The selected upstream route does not support encrypted Responses compaction. Codex should use its local context-checkpoint summary fallback."
                                    }
                                })),
                            )
                                .into_response(),
                        );
                            continue;
                        }
                        if client_has_audio
                            && (audio_refused.lock().unwrap().contains(&route.id)
                                || audio::blocked(&app, route))
                        {
                            if let Some(adapted) = historical_audio.take() {
                                client_body = adapted;
                                client_has_audio = audio::has_audio(&client_body);
                            } else {
                                drop(permit);
                                continue;
                            }
                        }
                        let Some((route_key, account_id)) = upstream_key(&app, route).await else {
                            last = Some((
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error":{"message":"Provider account is signed out or expired","type":"authentication_error"}})),
                    ).into_response());
                            continue;
                        };
                        let mut permit_guard = Some(permit);
                        let mut context_truncation_stream_fallback_used = false;
                        let protocol_ttl = app
                            .settings
                            .timeout("YOUNG_ROUTER_PROTOCOL_FALLBACK_TTL_SECONDS");
                        let mut learned = route
                            .state
                            .lock()
                            .unwrap()
                            .learned
                            .filter(|(_, t)| protocol_ttl.is_some_and(|ttl| t.elapsed() < ttl))
                            .map(|(w, _)| w);
                        if learned.is_none()
                            && protocol_ttl.is_some()
                            && !route.fixed
                            && !count_tokens
                            && !compact
                            && !direct
                            && !route_image_only
                            && !media
                        {
                            learned =
                                protocol_fallback_cached_wire(&app.settings, route, client_wire);
                        }
                        let buddy = route.managed_provider.as_deref().filter(|p| crate::workbuddy::PROVIDERS.contains(p));
                        let free_model = route.managed_provider.as_deref().and_then(|provider| {
                            crate::our_free_model::Runtime::wire(provider, route.probe_model())
                                .and_then(|wire| app.our_free_model.get().map(|runtime| (provider, wire, runtime)))
                        });
                        let first = if count_tokens {
                            Wire::Messages
                        } else if compact {
                            Wire::Responses
                        } else if direct {
                            Wire::Chat
                        } else if route_image_only || media {
                            Wire::Images
                        } else if let Some((_, wire, _)) = free_model {
                            wire
                        } else if route.fixed {
                            if route.forces_responses_wire()
                                && route.info["upstream_url_surface"].as_str()
                                    == Some("openai/chat")
                                && client_wire != Wire::Chat
                            {
                                Wire::Chat
                            } else {
                                route.wire
                            }
                        } else if route.forces_responses_wire() && client_wire != Wire::Messages {
                            Wire::Responses
                        } else {
                            learned.unwrap_or(client_wire)
                        };
                        let mut wire = first;
                        let cached_web_search =
                            if client_wire == Wire::Responses && wire == Wire::Responses {
                                capability_state::web_search_unsupported_cached(
                                    &app,
                                    route,
                                    &client_body,
                                    wire,
                                )
                            } else {
                                None
                            };
                        if let Some(state) = cached_web_search.as_ref()
                            && capability_state::route_has_chat_surface(route)
                        {
                            wire = Wire::Chat;
                            let expires_at = state["expires_at"].as_f64().unwrap_or_default();
                            app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &client_body,
                                "web_search_tool_unsupported_cache_hit",
                                json!({
                                    "model":name,
                                    "deployment_id":route.id,
                                    "route_key":route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                    "order":route.order,
                                    "cache_key":capability_state::web_search_cache_key_for(route,&client_body,wire),
                                    "expires_at":expires_at,
                                    "remaining_seconds":((expires_at - capability_state::unix_now()).max(0.0) * 1000.0).round() / 1000.0,
                                    "surface":state.get("surface").cloned().unwrap_or(Value::Null),
                                    "family":state.get("family").cloned().unwrap_or(Value::Null),
                                    "request":capability_state::trace_request_summary_for_web_search(&client_body,name,route,state,app.settings.trace_preview_limit())
                                }),
                            ),
                        );
                        }
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &client_body,
                                "selected_deployment",
                                json!({
                                    "function_name": operation,
                                    "deployment": trace_details::deployment(route, Some(wire)),
                                    "request": image_inputs::attach_image_budget(
                                        trace_details::request_summary_with_origin(
                                            &client_body,
                                            route,
                                            client_wire,
                                            wire,
                                            &app.settings,
                                        gemini_origin.as_ref(),
                                        ),
                                        &client_body,
                                    ),
                                    "target_order": route.order,
                                    "excluded_deployment_ids": [],
                                }),
                            ),
                        );
                        request_attempt.select(route, wire);
                        if client_wire == Wire::Responses
                            && operation == "responses"
                            && wire != Wire::Responses
                            && responses_bridge::request_hosted_computer_blocks_chat_bridge(
                                &client_body,
                            )
                        {
                            return responses_bridge::hosted_computer_unavailable_response(
                                &client_body,
                            );
                        }
                        if client_wire == Wire::Responses
                            && operation == "responses"
                            && capability_state::needs_compaction_capability_probe(
                                route,
                                &client_body,
                            )
                        {
                            let probe = capability_state::ensure_compaction_capability(
                                &app,
                                route,
                                name,
                                &route_key,
                                account_id.as_deref(),
                                &client_body,
                            )
                            .await;
                            if probe == "unsupported" {
                                drop(permit_guard.take());
                                last = Some(
                                (
                                    StatusCode::UNPROCESSABLE_ENTITY,
                                    Json(json!({
                                        "error": {
                                            "type": "invalid_request_error",
                                            "code": "upstream_compaction_unsupported",
                                            "message": "The selected upstream route does not support encrypted Responses compaction. Codex should use its local context-checkpoint summary fallback."
                                        }
                                    })),
                                )
                                    .into_response(),
                            );
                                continue;
                            }
                        }
                        let mut image_bridge = false;
                        let mut thinking_retry = None;
                        let mut workbuddy_channel_retry: Option<Value> = None;
                        let mut workbuddy_paid_retry_used = false;
                        let mut workbuddy_paid_retry_active = false;
                        let mut workbuddy_paid_notice: Option<String> = None;
                        let mut replay_retries: Vec<(Wire, reasoning_replay::RetryState)> = Vec::new();
                        let mut attempt_wire = wire;
                        let mut replay_elided = false;
                        let mut forced_choice_retried = false;
                        let mut responses_context_truncation_fallback_error_logged = false;
                        let mut responses_context_truncation_fallback_original_exception: Option<
                            Value,
                        > = None;
                        let mut context_attempt = 0usize;
                        let mut same_retries_left =
                            recovery::same_deployment_retries(&app.settings);
                        let mut video_json_retried = false;
                        let mut video_json_json_attempt: Option<bool> = None;
                        let mut web_search_bridge_retried = false;
                        let mut responses_tool_adapter_forced = false;
                        let mut responses_tool_adapter_logged = false;
                        let mut responses_tool_adapter_chat_retried = false;
                        let mut responses_chat_bridge_retried = false;
                        let mut responses_chat_bridge_preemptive_logged = false;
                        let mut responses_chat_bridge_preemptive_retried = false;
                        let mut responses_chat_bridge_preemptive_reason: Option<&'static str> =
                            None;
                        let mut responses_chat_bridge_empty_retried = false;
                        let mut responses_chat_bridge_empty_retry_pending = false;
                        let mut retry_output_cap = None;
                        let route_reasoning_policy =
                            if route_image_only || route.video() || route.audio {
                                None
                            } else {
                                let mut providers: Vec<String> = Vec::new();
                                if !route.custom_provider.trim().is_empty() {
                                    providers.push(route.custom_provider.clone());
                                }
                                if let Some(provider) = route
                                    .info
                                    .get("provider")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|provider| !provider.is_empty())
                                {
                                    if !providers
                                        .iter()
                                        .any(|existing| existing.eq_ignore_ascii_case(provider))
                                    {
                                        providers.push(provider.to_owned());
                                    }
                                }
                                if let Some(provider) = route.managed_provider.as_deref()
                                    && !providers
                                        .iter()
                                        .any(|existing| existing.eq_ignore_ascii_case(provider))
                                {
                                    providers.push(provider.to_owned());
                                }
                                let metadata = crate::model_contexts::ListingMetadata::new(
                                    &cfg.doc,
                                    Some(&app.file),
                                );
                                metadata.reasoning_for_route(
                                    &name,
                                    &route.stored_model,
                                    route.info.get("model").and_then(Value::as_str),
                                    &providers,
                                )
                            };
                        let mut reasoning_effort_normalization_logged = false;
                        let mut reasoning_compat_candidates: std::collections::VecDeque<
                            reasoning_mapping::ReasoningCompatCandidate,
                        > = std::collections::VecDeque::new();
                        let mut reasoning_compat_original_exception: Option<Value> = None;
                        let mut reasoning_compat_active_mode: Option<&'static str> = None;
                        let mut reasoning_compat_body: Option<Value> = None;
                        let mut reasoning_compat_finished = false;
                        let mut upstream_session_renewed = false;
                        let mut fake_stream_active;
                        'candidate: loop {
                            if attempt_wire != wire {
                                request_attempt.select(route, wire);
                                attempt_wire = wire;
                            }
                            let retry_index = replay_retries
                                .iter()
                                .position(|(owner, _)| *owner == wire)
                                .unwrap_or_else(|| {
                                    replay_retries.push((wire, reasoning_replay::RetryState::default()));
                                    replay_retries.len() - 1
                                });
                            let retry_state = &mut replay_retries[retry_index].1;
                            if !image_bridge && ephone_media::enabled(route, operation) {
                                return ephone_media::create(
                                    &app,
                                    route,
                                    operation,
                                    &client_body,
                                    upload.as_ref(),
                                )
                                .await;
                            }
                            if !image_bridge
                                && (video
                                    || matches!(operation, "images/generations" | "images/edits"))
                                && tasks::tasks_url(&route.base).is_some()
                            {
                                let response = tasks::create(
                                    &app,
                                    route,
                                    operation,
                                    &client_body,
                                    upload.as_ref(),
                                )
                                .await;
                                if response.status().is_success()
                                    || (candidates.is_empty() && groups.is_empty())
                                {
                                    return response;
                                }
                                last = Some(response);
                                break;
                            }
                            let native_gemini = if route.native_gemini {
                                gemini_client.as_ref().map(|gemini| {
                                    let input = if internal_followup {
                                        native_gemini_followup
                                            .clone()
                                            .unwrap_or_else(|| client_body.clone())
                                    } else {
                                        generation_request
                                            .clone()
                                            .unwrap_or_else(|| gemini.body.clone())
                                    };
                                    let input = gemini_native::with_public_model(
                                        &input,
                                        &gemini.path_model,
                                    );
                                    gemini_native::NativeGeminiRequest::for_route(
                                        &cfg,
                                        route,
                                        if internal_followup {
                                            gemini_adapter::GeminiAction::GenerateContent
                                        } else {
                                            gemini.action
                                        },
                                        &input,
                                    )
                                })
                            } else {
                                None
                            };
                            let native_gemini = match native_gemini {
                                Some(Ok(request)) => Some(request),
                                Some(Err(error)) => {
                                    let status = error.status_code();
                                    last = Some((status, Json(error.error_body())).into_response());
                                    break;
                                }
                                None => None,
                            };
                            let endpoint = native_gemini
                                .as_ref()
                                .map(|request| request.target().url().to_owned())
                                .unwrap_or_else(|| {
                                    if let Some((provider, _, runtime)) = free_model && !image_bridge && !media && !direct && !native_operation {
                                        return runtime.endpoint(provider, wire);
                                    }
                                    if buddy.is_some() && wire == Wire::Chat && !image_bridge && !media && !direct && !native_operation {
                                        return format!("{}/chat/completions", route.base.trim_end_matches('/'));
                                    }
                                    if !image_bridge && (media || direct || native_operation) {
                                        wire::endpoint_for(&route.base, operation)
                                    } else {
                                        wire.endpoint(&route.base)
                                    }
                                });
                            let upstream_model = route.upstream_model_for(client_wire, wire);
                            let video_request = (video && !image_bridge).then(|| {
                                video_json::Request::new(
                                    &client_body,
                                    upload.as_ref(),
                                    upstream_model,
                                )
                            });
                            let json_attempt = *video_json_json_attempt.get_or_insert_with(|| {
                                video_request
                                    .as_ref()
                                    .is_some_and(|request| request.should_json_first())
                            });
                            let responses_compaction_tool_retry = client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && operation == "responses"
                                && audio_compaction
                                && responses_tool_adapter_forced;
                            let responses_tool_adapter = client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && operation == "responses"
                                && !audio_compaction
                                && (responses_tool_adapter_forced
                                    || responses_bridge::needs_responses_tool_adapter(
                                        &client_body,
                                        &route.info,
                                        codex_request,
                                        &browser_compat::api_base_host(&route.base),
                                    ));
                            if responses_tool_adapter && !responses_tool_adapter_logged {
                                responses_tool_adapter_logged = true;
                                let fields = if responses_tool_adapter_forced {
                                    json!({
                                        "deployment_id": route.id,
                                        "deployment_order": route.order,
                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                        "fallback_reason": "native_client_tools_unsupported"
                                    })
                                } else {
                                    json!({
                                        "deployment_id": route.id,
                                        "deployment_order": route.order,
                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                        "preemptive_reason": "client_tools_need_responses_tool_adapter"
                                    })
                                };
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "responses_tool_adapter_start",
                                        fields,
                                    ),
                                );
                            }
                            if client_wire == Wire::Responses
                                && operation == "responses"
                                && wire == Wire::Chat
                                && !responses_chat_bridge_retried
                                && !web_search_bridge_retried
                                && !responses_chat_bridge_preemptive_logged
                            {
                                responses_chat_bridge_preemptive_logged = true;
                                let preemptive_reason = if first != Wire::Chat
                                    && responses_bridge::has_hosted_web_search(&client_body)
                                {
                                    "hosted_web_search_native_unsupported"
                                } else {
                                    "responses_endpoint_unsupported"
                                };
                                responses_chat_bridge_preemptive_reason = Some(preemptive_reason);
                                app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &client_body,
                                    "responses_chat_bridge_preemptive_start",
                                    json!({
                                        "deployment_id": route.id,
                                        "deployment_order": route.order,
                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                        "preemptive_reason": preemptive_reason
                                    }),
                                ),
                            );
                            }
                            let retrying_thinking = thinking_retry.is_some();
                            let mut route_body = client_body.clone();
                            if let Some(override_body) = reasoning_compat_body.take() {
                                route_body = override_body;
                            }
                            history_repairs.apply(&mut route_body);
                            if operation == "messages" && wire == Wire::Messages {
                                wire::group_cached_text_history(&mut route_body, upstream_model);
                            }
                            if let Some(flattened) =
                                crate::responses_request::with_codex_function_call_output_text(
                                    &route_body,
                                    responses_codex_client,
                                    wire == Wire::Chat,
                                )
                            {
                                route_body = flattened;
                            }
                            if client_wire == Wire::Responses
                                && operation == "responses"
                                && let Some(filtered) =
                                    crate::responses_request::without_rejected_reasoning(
                                        &route_body,
                                        &route.id,
                                        &app.affinity.rejected_reasoning(
                                            &app.settings,
                                            affinity_session.as_deref(),
                                            name,
                                            &route.id,
                                        ),
                                    )
                            {
                                let skipped = route_body["input"].as_array().map_or(0, Vec::len)
                                    - filtered["input"].as_array().map_or(0, Vec::len);
                                route_body = filtered;
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "responses_rejected_reasoning_skipped",
                                        json!({
                                            "deployment_id": route.id,
                                            "deployment_order": route.order,
                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "count": skipped,
                                        }),
                                    ),
                                );
                            }
                            let tool_history = if client_wire == Wire::Responses && wire == Wire::Responses && operation == "responses" && crate::affinity::enabled(&app.settings) {
                                crate::responses_request::tool_replay_history(&route_body, &headers, name)
                            } else { None };
                            if client_wire == Wire::Responses && wire == Wire::Responses {
                                let route_host = browser_compat::api_base_host(&route.base);
                                if let Some(history) = &tool_history
                                    && !crate::responses_request::request_route_keeps_agent_message_items(&route_host)
                                    && let Some(cutoff) = app.affinity.tool_cutoff(affinity_session.as_deref(), name, &route.id, history)
                                {
                                    let count = crate::responses_request::archive_tool_history(&mut route_body, history, cutoff);
                                    if count > 0 {
                                        app.activity.record("route-trace", codex_contract::route_trace(&client_body, "responses_stable_tool_replay", json!({
                                            "deployment_id":route.id, "deployment_order":route.order,
                                            "route_key":route.info.get("route_key"), "count":count
                                        })));
                                    }
                                }
                                let route_provider = route.info["provider"]
                                    .as_str()
                                    .unwrap_or("")
                                    .trim()
                                    .to_ascii_lowercase();
                                let route_is_openrouter = matches!(
                                    route_provider.as_str(),
                                    "openrouter" | "openrouter.ai"
                                ) || route_host == "openrouter.ai"
                                    || route_host.ends_with(".openrouter.ai");
                                if route_is_openrouter {
                                    let supports_responses =
                                        route.info["supports_responses_web_search"].as_bool();
                                    let supports_search =
                                        route.info["supports_web_search"].as_bool();
                                    let probe = crate::responses_request::codex_openrouter_search_capability_probe(
                                        &route_body,
                                    )
                                    .unwrap_or_else(|| route_body.clone());
                                    let cached = capability_state::web_search_unsupported_cached(
                                        &app, route, &probe, wire,
                                    )
                                    .is_some();
                                    let support = if supports_responses == Some(false)
                                        || supports_search == Some(false)
                                    {
                                        Some(false)
                                    } else if cached {
                                        Some(false)
                                    } else if supports_responses == Some(true)
                                        || supports_search == Some(true)
                                        || route_host == "api.openai.com"
                                    {
                                        Some(true)
                                    } else {
                                        None
                                    };
                                    if let Some(updated) =
                                        crate::responses_request::with_codex_openrouter_native_web_search_tool(
                                            &route_body,
                                            responses_codex_client,
                                            audio_compaction,
                                            route_is_openrouter,
                                            support,
                                        )
                                    {
                                        route_body = updated;
                                    }
                                }
                            }
                            let dropped_reasoning_efforts =
                                reasoning_mapping::normalize_unspecified_effort(&mut route_body);
                            if !dropped_reasoning_efforts.is_empty()
                                && !reasoning_effort_normalization_logged
                            {
                                reasoning_effort_normalization_logged = true;
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "reasoning_unspecified_effort_normalized",
                                        json!({
                                            "model": name,
                                            "deployment_id": route.id,
                                            "dropped_efforts": dropped_reasoning_efforts,
                                        }),
                                    ),
                                );
                            }
                            if let Some(capability) = route_reasoning_policy.as_ref() {
                                reasoning_mapping::map_reasoning_fields(
                                    &mut route_body,
                                    capability,
                                );
                            }
                            if reasoning_mapping::request_has_reasoning_parameters(&route_body)
                                && let Some(cached) =
                                    reasoning_mapping::cached_reasoning_parameters_compat(
                                        &app, route,
                                    )
                            {
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "reasoning_parameters_compat_cache_hit",
                                        json!({
                                            "deployment_id": route.id,
                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "cache_key": format!("id:{}", route.id.trim()),
                                            "expires_at": cached.expires_at,
                                            "remaining_seconds": cached.remaining_seconds,
                                            "request": trace_details::request_summary_with_origin(
                                                &route_body,
                                                route,
                                                client_wire,
                                                wire,
                                                &app.settings,
                                            gemini_origin.as_ref(),
                                            ),
                                        }),
                                    ),
                                );
                                if let Some(applied) =
                                    reasoning_mapping::with_model_reasoning_parameter_support(
                                        &route_body,
                                        &cached.mode,
                                        route_reasoning_policy.as_ref(),
                                    )
                                {
                                    let applied_summary = trace_details::request_summary_with_origin(
                                        &applied.body,
                                        route,
                                        client_wire,
                                        wire,
                                        &app.settings,
                                    gemini_origin.as_ref(),
                                    );
                                    route_body = applied.body;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "reasoning_parameters_compat_applied",
                                            json!({
                                                "deployment_id": route.id,
                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                "mode": applied.mode,
                                                "request": applied_summary,
                                            }),
                                        ),
                                    );
                                }
                            }
                            let mut translated = if let Some(repaired) = thinking_retry.take() {
                                repaired
                            } else if let Some(repaired) = workbuddy_channel_retry.take() {
                                repaired
                            } else if let Some(repaired) = retry_state.body.clone() {
                                repaired
                            } else if image_bridge {
                                crate::media::image_request(
                                    &client_body,
                                    upload.as_ref(),
                                    wire,
                                    upstream_model,
                                )
                            } else {
                                let mut translated_route_body = route_body.clone();
                                if let Some(surface) = wire_surface(wire)
                                    && let Some(object) = translated_route_body.as_object_mut()
                                {
                                    object.insert(
                                        "_young_router_upstream_url_surface".into(),
                                        json!(surface),
                                    );
                                }
                                wire::translate(
                                    &translated_route_body,
                                    client_wire,
                                    wire,
                                    upstream_model,
                                )
                            };
                            if client_wire == Wire::Messages
                                && let Some(capability) = route_reasoning_policy.as_ref()
                            {
                                // The Messages bridge derives a reasoning effort for
                                // `thinking: {"type":"disabled"}`; reconcile that
                                // derived value with this deployment's supported levels.
                                reasoning_mapping::map_reasoning_fields(&mut translated, capability);
                            }
                            if claude_server_review && wire == Wire::Messages {
                                // The upstream itself can produce server verdicts;
                                // pass the review context through rather than
                                // answering on its behalf. Only bridged wires are
                                // stripped by `wire::translate` above.
                                if let Some(safeguards) = client_body.get("safeguards")
                                    && let Some(object) = translated.as_object_mut()
                                {
                                    object.insert("safeguards".into(), safeguards.clone());
                                }
                            }
                            history_repairs.apply(&mut translated);
                            if responses_chat_bridge_empty_retry_pending {
                                responses_bridge::append_empty_retry_instruction(&mut translated);
                                responses_chat_bridge_empty_retry_pending = false;
                            }
                            if client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && !crate::responses_request::request_route_keeps_agent_message_items(
                                    &browser_compat::api_base_host(&route.base),
                                )
                                && let Some(bridged) =
                                    reasoning_replay::with_agent_message_items_as_user_messages(
                                        &translated,
                                    )
                            {
                                let converted = bridged.stats["converted"].clone();
                                let dropped_empty = bridged.stats["dropped_empty"].clone();
                                let dropped_encrypted_parts =
                                    bridged.stats["dropped_encrypted_parts"].clone();
                                translated = bridged.body;
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "agent_message_items_bridged",
                                        json!({
                                            "converted": converted,
                                            "dropped_empty": dropped_empty,
                                            "dropped_encrypted_parts": dropped_encrypted_parts,
                                        }),
                                    ),
                                );
                            }
                            if client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && operation == "responses"
                                && !audio_compaction
                                && !route.base.is_empty()
                                && browser_compat::api_base_host(&route.base) != "api.openai.com"
                                && translated
                                    .get("use_chat_completions_api")
                                    .and_then(Value::as_bool)
                                    != Some(true)
                                && let Some(items) =
                                    translated.get("input").and_then(Value::as_array).cloned()
                            {
                                let prefix_end = replay::immutable_replay_prefix_end(&items);
                                let (rewritten_suffix, lifted_images) =
                                    responses_bridge::with_responses_tool_output_images(
                                        &items[prefix_end..],
                                    );
                                if lifted_images > 0 {
                                    let mut updated = items[..prefix_end].to_vec();
                                    updated.extend(rewritten_suffix);
                                    translated["input"] = Value::Array(updated);
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_native_tool_output_images_lifted",
                                            json!({
                                                "lifted_tool_output_images": lifted_images
                                            }),
                                        ),
                                    );
                                }
                            }
                            let learned_output_cap = retry_output_cap
                                .or_else(|| output_token_cap::learned_cap(&app, route));
                            if let Some(cap) = learned_output_cap
                                && output_token_cap::strip_context_sized_budget(
                                    &mut translated,
                                    Some(cap),
                                )
                            {
                                app.activity.record(
                                    "route-trace",
                                    json!({
                                        "event":"output_token_budget_omitted",
                                        "model":name,
                                        "deployment_id":route.id,
                                        "learned_cap":cap
                                    }),
                                );
                            }
                            if let Some(cap) = learned_output_cap
                                && output_token_cap::clamp_budget(&mut translated, cap)
                            {
                                app.activity.record(
                                    "route-trace",
                                    json!({
                                        "event":"output_token_cap_applied",
                                        "model":name,
                                        "deployment_id":route.id,
                                        "cap":cap
                                    }),
                                );
                            }
                            if responses_compaction_tool_retry {
                                responses_bridge::prepare_responses_compaction_tool_surface(
                                    &mut translated,
                                );
                            } else if responses_tool_adapter {
                                let mode = if responses_tool_adapter_forced {
                                    responses_bridge::ResponsesToolAdapterMode::Fallback {
                                        native_error: true,
                                    }
                                } else {
                                    responses_bridge::ResponsesToolAdapterMode::Preemptive
                                };
                                responses_bridge::remember_bridge_model_group_from(
                                    &mut translated,
                                    &client_body,
                                );
                                responses_bridge::prepare_responses_tool_adapter_with_mode(
                                    &mut translated,
                                    mode,
                                );
                            } else if client_wire == Wire::Responses && wire == Wire::Responses {
                                let host = browser_compat::api_base_host(&route.base);
                                let adapter_attempted = translated
                                    .get("litellm_metadata")
                                    .and_then(|value| value.get("responses_tool_adapter_attempted"))
                                    .and_then(Value::as_bool)
                                    == Some(true);
                                if let Some(updated) =
                                    responses_bridge::prepare_responses_native_client_tool_passthrough(
                                        &translated,
                                        &host,
                                        &route.info,
                                        audio_compaction,
                                        adapter_attempted,
                                    )
                                {
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_native_client_tools_flattened",
                                            json!({
                                                "deployment_id": route.id,
                                                "reason": if audio_compaction { "codex_compaction" } else { "additional_tools_lifted" },
                                            }),
                                        ),
                                    );
                                    translated = updated;
                                }
                            }
                            if wire == Wire::Messages && !native_operation && !image_bridge
                                && crate::model_contexts::claude_prompt_caching(upstream_model, &route.info)
                            {
                                responses_bridge::mark_anthropic_cache_prefix(
                                    &mut translated,
                                    headers.get("user-agent").and_then(|value| value.to_str().ok()),
                                );
                            }
                            let fingerprint_headers = fingerprint::header_marks(&headers, route);
                            let fingerprint_body_marks =
                                if wire == Wire::Messages && fingerprint_headers.active {
                                    fingerprint::mark_body(&mut translated)
                                } else {
                                    Vec::new()
                                };
                            let official_deepseek = codex_contract::targets_official_deepseek(&endpoint);
                            let deepseek_replay = official_deepseek
                                || upstream_model.to_ascii_lowercase().contains("deepseek");
                            let thinking_route = wire == Wire::Messages
                                && !native_operation
                                && !image_bridge
                                && deepseek_replay;
                            let session = if thinking_route {
                                Some(
                                    thinking_session
                                        .get_or_insert_with(|| {
                                            thinking::session(&client_body, &headers)
                                        })
                                        .as_str(),
                                )
                            } else {
                                None
                            };
                            let requirement = session.and_then(|id| {
                                route
                                    .state
                                    .lock()
                                    .unwrap()
                                    .thinking
                                    .lookup(id, Instant::now())
                            });
                            if !retrying_thinking
                                && requirement == Some(Requirement::Required)
                                && let Some(repaired) =
                                    thinking_block_replay::with_inserted_thinking_blocks(
                                        &translated,
                                    )
                            {
                                translated = repaired;
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "thinking_block_replay_applied",
                                        json!({
                                            "model":name,
                                            "order":route.order,
                                            "deployment_id":route.id,
                                            "route_key":route.info["route_key"].as_str()
                                        }),
                                    ),
                                );
                            }
                            let reasoning_replay_key = (wire != Wire::Messages)
                                .then(|| reasoning_replay::requirement_key(&route.id, &translated))
                                .flatten();
                            if !retry_state.reasoning_replay_retried
                                && reasoning_replay_key
                                    .as_deref()
                                    .is_some_and(|key| reasoning_replay::required(&app, key))
                                && let Some(repaired) = reasoning_replay::with_reasoning_text_replay(
                                    &translated,
                                    deepseek_replay,
                                )
                            {
                                translated = repaired;
                                app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &client_body,
                                    "responses_reasoning_text_replay_applied",
                                    json!({
                                        "model":name,
                                        "order":route.order,
                                        "deployment_id":route.id,
                                        "route_key":route.info["route_key"].as_str(),
                                        "wire":reasoning_replay_key.as_deref().and_then(|key| key.rsplit(':').next())
                                    }),
                                ),
                            );
                            }
                            let signature_session = thinking::session(&client_body, &headers);
                            let signature_key = thinking_signature_replay::requirement_key(
                                &signature_session,
                                &route.id,
                            );
                            let signature_status = signature_key.as_deref().and_then(|key| {
                                thinking_signature_replay::requirement_status(&app, key)
                            });
                            if !retry_state.thinking_signature_retried
                                && signature_status.as_deref() == Some("unsigned")
                                && let Some(repaired) =
                                    thinking_signature_replay::with_blanked_thinking_signatures(
                                        &translated,
                                    )
                            {
                                translated = repaired;
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "thinking_signature_replay_applied",
                                        json!({
                                            "model":name,
                                            "order":route.order,
                                            "deployment_id":route.id,
                                            "route_key":route.info["route_key"].as_str()
                                        }),
                                    ),
                                );
                            }
                            let thinking_trace_context =
                                codex_contract::route_trace_context(&client_body);
                            let record_repair = |accepted| {
                                if retrying_thinking && let Some(id) = session {
                                    route.state.lock().unwrap().thinking.record(
                                        id,
                                        accepted,
                                        Instant::now(),
                                    );
                                    let (status, ttl_seconds) = if accepted {
                                        ("required", thinking_block_replay::REQUIREMENT_TTL_SECONDS)
                                    } else {
                                        ("declined", thinking_block_replay::DECLINED_TTL_SECONDS)
                                    };
                                    app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace_from_context(
                                        &thinking_trace_context,
                                        "thinking_block_replay_recorded",
                                        json!({
                                            "model":name,
                                            "order":route.order,
                                            "deployment_id":route.id,
                                            "route_key":route.info["route_key"].as_str(),
                                            "cache_key":thinking_block_replay::requirement_cache_key(id, &route.id),
                                            "status":status,
                                            "ttl_seconds":ttl_seconds
                                        }),
                                    ),
                                );
                                }
                            };
                            if official_deepseek {
                                let (adapted, forced_adapted) =
                                    codex_contract::deepseek_pre_send_adaptation(
                                        &translated,
                                        wire_surface(wire).unwrap_or(""),
                                        true,
                                    );
                                if adapted != translated {
                                    translated = adapted;
                                }
                                if forced_adapted {
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "deepseek_forced_tool_choice_adapted",
                                            json!({"automatic": true}),
                                        ),
                                    );
                                }
                            }
                            let mut system_prompt_state = None;
                            if !internal_followup
                                && client_wire == Wire::Chat
                                && wire == Wire::Chat
                                && operation == "chat/completions"
                            {
                                if let Some(prepared) =
                                    system_prompt_guard::prepare_deployment_call(
                                        &translated,
                                        Some("acompletion"),
                                        name,
                                        &route.id,
                                        owned_generation_tools.as_ref(),
                                    )
                                {
                                    translated = prepared;
                                }
                                system_prompt_state =
                                    system_prompt_guard::state_for_request(&translated)
                                        .filter(|state| !state.marker.is_empty());
                            }
                            let is_stream = native_gemini.as_ref().map_or(streaming, |native| native.target().is_streaming());
                            let collect_stream = auto_stream && !internal_followup
                                && native_gemini.is_none() && !route.image() && !route.video() && !route.audio
                                && matches!(wire, Wire::Messages | Wire::Chat | Wire::Responses)
                                && !reasoning_capability::should_fake_stream(
                                    &cfg.model_cost, &Value::String(route.stored_model.clone()), &Value::Bool(true)
                                ).fake;
                            if collect_stream {
                                auto_stream::prepare(&mut translated, wire);
                            }
                            // The WorkBuddy chat wire enforces rules an
                            // OpenAI-compatible client does not know; shape the
                            // final upstream body the way the staged library did.
                            let buddy_chat_send = buddy.is_some()
                                && wire == Wire::Chat
                                && !image_bridge
                                && !media
                                && !direct
                                && !native_operation;
                            if buddy_chat_send {
                                workbuddy::prepare_chat_body(&mut translated);
                            }
                            if let Some((provider, _, runtime)) = free_model && !image_bridge && !media && !direct && !native_operation {
                                if let Err(status) = runtime.prepare(provider, upstream_model, wire, &mut translated).await {
                                    return (status,Json(json!({"error":{"message":"Our Free Model catalog does not provide this model"}}))).into_response();
                                }
                            }
                            if wire == Wire::Responses {
                                let fake_stream = reasoning_capability::should_fake_stream(
                                    &cfg.model_cost,
                                    &Value::String(route.stored_model.clone()),
                                    &Value::Bool(streaming),
                                );
                                let provider = if !route.custom_provider.trim().is_empty() {
                                    route.custom_provider.trim().to_owned()
                                } else {
                                    route
                                        .stored_model
                                        .split_once('/')
                                        .map(|(prefix, _)| prefix.to_owned())
                                        .unwrap_or_default()
                                };
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "openai_responses_fake_stream",
                                        json!({
                                            "model": route.stored_model,
                                            "provider": provider,
                                            "fake": fake_stream.fake,
                                            "source": fake_stream.source,
                                        }),
                                    ),
                                );
                                fake_stream_active =
                                    fake_stream.fake && client_wire == Wire::Responses;
                                if fake_stream_active
                                    && let Some(object) = translated.as_object_mut()
                                {
                                    object.remove("stream");
                                }
                            } else {
                                fake_stream_active = false;
                            }
                            if responses_codex_client && let Some(object) = translated.as_object_mut() {
                                object.remove("proxy_server_request");
                            }
                            let session_cache_key = (client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && operation == "responses"
                                && !audio_compaction
                                && client_body.get("previous_response_id").is_none_or(Value::is_null)
                                && translated["input"].is_array()
                                && crate::affinity::enabled(&app.settings))
                                .then(|| affinity_session.as_deref().zip(client_body["prompt_cache_key"].as_str().filter(|key| !key.trim().is_empty())))
                                .flatten();
                            if let Some((session, original)) = session_cache_key
                                && let Some(replacement) = app.affinity.upstream_cache_key(session, name, &route.id, original)
                            {
                                translated["prompt_cache_key"] = replacement.into();
                            } else if client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && operation == "responses"
                                && client_body.get("previous_response_id").is_none_or(Value::is_null)
                                && translated["input"].is_array()
                                && let Some(cache_key) = generated_prompt_cache_key.as_ref()
                            {
                                translated["prompt_cache_key"] = cache_key.clone().into();
                            }
                            let browser_headers_forced = browser_compatible_headers_retried
                                || browser_compat::request_forces_browser_compatible_headers(
                                    &client_body,
                                );
                            let browser_headers_host =
                                browser_compat::api_base_needs_browser_compatible_headers(
                                    &route.base,
                                );
                            let incoming_user_agent = headers
                                .get("user-agent")
                                .and_then(|value| value.to_str().ok())
                                .filter(|value| !value.trim().is_empty());
                            let header_request = if collect_stream { &translated } else { &client_body };
                            let response_headers = if client_wire == Wire::Responses {
                                crate::responses_request::response_request_headers(
                                    header_request,
                                    &headers,
                                    audio_compaction,
                                )
                            } else {
                                crate::responses_request::with_streaming_plaintext_headers(
                                    header_request,
                                )
                                .unwrap_or_default()
                            };
                            let response_header_names: std::collections::HashSet<String> =
                                response_headers
                                    .iter()
                                    .map(|(name, _)| name.to_ascii_lowercase())
                                    .collect();
                            let request_url = if native_gemini.is_some() || query.is_empty() {
                                endpoint.clone()
                            } else if endpoint.contains('?') {
                                format!("{endpoint}&{}", query.trim_start_matches('?'))
                            } else {
                                format!("{endpoint}{query}")
                            };
                            let mut builder = app.client.request(method.clone(), request_url);
                            let mut upstream_stream = is_stream;
                            let mut wire_tool_choice = None;
                            let mut buddy_prepared_body: Option<Value> = None;
                            // The library's chat identity headers, computed
                            // before the generic defaults so those defer to it.
                            let buddy_identity_headers: Vec<(String, String)> = if buddy_chat_send {
                                workbuddy::chat_headers(
                                    buddy == Some(crate::workbuddy::GLOBAL),
                                    workbuddy::stable_conversation_id(&translated),
                                )
                            } else {
                                Vec::new()
                            };
                            let buddy_header = |name: &str| {
                                buddy_identity_headers
                                    .iter()
                                    .find(|(key, _)| key == name)
                                    .map(|(_, value)| value.as_str())
                            };
                            builder = if let Some(native) = native_gemini.as_ref() {
                                builder.json(native.body())
                            } else if json_attempt
                                && let Some(payload) = video_request
                                    .as_ref()
                                    .and_then(video_json::Request::json_payload)
                            {
                                builder.json(payload)
                            } else if let Some(parts) = &upload
                                && !image_bridge
                            {
                                match parts.form(upstream_model) {
                                    Ok(form) => builder.multipart(form),
                                    Err(_) => return StatusCode::BAD_REQUEST.into_response(),
                                }
                            } else if let Some(request) = video_request.as_ref() {
                                match request.multipart_form() {
                                    Ok(form) => builder.multipart(form),
                                    Err(_) => return StatusCode::BAD_REQUEST.into_response(),
                                }
                            } else {
                                // `_without_internal_request_keys` is the last
                                // stop before the provider payload: this
                                // proxy's routing keys must not reach a
                                // payload validator.
                                let without_internal =
                                    crate::responses_request::without_internal_request_keys(
                                        &translated,
                                    );
                                let raw_base = without_internal.as_ref().unwrap_or(&translated);
                                let base = if wire == Wire::Messages {
                                    crate::responses_bridge::lift_web_search_options_for_anthropic(
                                        raw_base,
                                    )
                                    .unwrap_or_else(|| raw_base.clone())
                                } else {
                                    raw_base.clone()
                                };
                                let body = crate::responses_request::lift_extra_body_passthrough(&base)
                                    .unwrap_or(base);
                                upstream_stream = body["stream"] == true;
                                if is_stream && client_wire == Wire::Responses {
                                    wire_tool_choice = codex_contract::required_tool_call_choice_on_wire(&body);
                                }
                                if buddy_chat_send {
                                    buddy_prepared_body = Some(body.clone());
                                }
                                builder.json(&body)
                            };
                            if let Some(native) = native_gemini.as_ref() {
                                builder = builder.headers(native.headers(&route_key));
                            } else {
                                if (wire != client_wire || legacy || video)
                                    && !response_header_names.contains("accept-encoding")
                                {
                                    builder = builder.header("accept-encoding", "identity")
                                }
                                for (k, v) in &headers {
                                    let n = k.as_str();
                                    if response_header_names.contains(&n.to_ascii_lowercase())
                                        || buddy_header(&n.to_ascii_lowercase()).is_some()
                                        || ((wire != client_wire || legacy || video)
                                        && n == "accept-encoding")
                                        || n.eq_ignore_ascii_case("host")
                                        || n.eq_ignore_ascii_case("connection")
                                        || n.eq_ignore_ascii_case("content-length")
                                        || n.eq_ignore_ascii_case("chatgpt-account-id")
                                        || n.eq_ignore_ascii_case("content-type")
                                        || (n.eq_ignore_ascii_case("user-agent")
                                            && (is_self_identifying_user_agent(
                                                v.to_str().unwrap_or_default(),
                                            ) || fingerprint_headers.user_agent.is_some()
                                                || browser_headers_forced
                                                || (browser_headers_host
                                                    && browser_compat::is_replaceable_default_user_agent(
                                                        v.to_str().unwrap_or_default(),
                                                    ))))
                                        || (n.eq_ignore_ascii_case("anthropic-beta")
                                            && fingerprint_headers.anthropic_beta.is_some())
                                        || ((browser_headers_forced || browser_headers_host)
                                            && (n.eq_ignore_ascii_case("accept")
                                                || n.eq_ignore_ascii_case("accept-language")))
                                        || is_proxy_credential_header(n)
                                        || matches!(
                                            n,
                                            "cookie"
                                                | "proxy-authorization"
                                                | "transfer-encoding"
                                                | "upgrade"
                                                | "te"
                                                | "trailer"
                                                | "x-litellm-core-session"
                                        )
                                    {
                                        continue;
                                    }
                                    builder = builder.header(k, v);
                                }
                                for (name, value) in &response_headers {
                                    builder = builder.header(name.as_str(), value.as_str());
                                }
                                if browser_headers_forced || browser_headers_host {
                                    if !response_header_names.contains("accept") {
                                        builder = builder.header("accept", browser_compat::ACCEPT);
                                    }
                                    builder = builder
                                        .header("accept-language", browser_compat::ACCEPT_LANGUAGE);
                                } else {
                                    if !headers.contains_key("accept")
                                        && !response_header_names.contains("accept")
                                        && buddy_header("accept").is_none()
                                    {
                                        builder = builder.header("accept", browser_compat::ACCEPT);
                                    }
                                    if !headers.contains_key("accept-language")
                                        && buddy_header("accept-language").is_none()
                                    {
                                        builder = builder
                                            .header("accept-language", "zh-CN,zh;q=0.9,en;q=0.8");
                                    }
                                }
                                if buddy_header("user-agent").is_some() {
                                    // The WorkBuddy identity below carries the
                                    // official client UA; no browser shaping.
                                } else if browser_headers_forced {
                                    let user_agent = incoming_user_agent
                                        .filter(|value| {
                                            browser_compat::is_browser_compatible_user_agent(value)
                                        })
                                        .unwrap_or_else(|| browser_user_agent());
                                    builder = builder.header("user-agent", user_agent);
                                } else if let Some(user_agent) = fingerprint_headers.user_agent {
                                    builder = builder.header("user-agent", user_agent);
                                } else if !headers.contains_key("user-agent")
                                    || headers.get("user-agent").is_some_and(|value| {
                                        value.to_str().is_ok_and(is_self_identifying_user_agent)
                                    })
                                    || (browser_headers_host
                                        && incoming_user_agent.is_some_and(
                                            browser_compat::is_replaceable_default_user_agent,
                                        ))
                                {
                                    builder = builder.header("user-agent", browser_user_agent());
                                }
                                if fingerprint_headers.x_app {
                                    builder = builder.header("x-app", fingerprint::APP_HEADER);
                                }
                                if let Some(beta) = fingerprint_headers.anthropic_beta.as_deref() {
                                    builder = builder.header("anthropic-beta", beta);
                                }
                                let mut applied_fingerprint_headers =
                                    fingerprint_headers.applied_names();
                                if browser_headers_forced {
                                    applied_fingerprint_headers
                                        .retain(|name| *name != "User-Agent");
                                }
                                fingerprint::record_applied(
                                    &app.activity,
                                    &client_body,
                                    route,
                                    applied_fingerprint_headers,
                                    &fingerprint_body_marks,
                                    wire == Wire::Messages,
                                );
                                if let Some((provider, _, _)) = free_model && !image_bridge && !media && !direct && !native_operation {
                                    if provider == crate::our_free_model::KILO {
                                        builder = builder.header("http-referer", "https://kilo.ai/").header("x-title", "Our Free Model");
                                    } else {
                                        builder = builder.bearer_auth("public");
                                        if wire == Wire::Messages && !headers.contains_key("anthropic-version") {
                                            builder = builder.header("anthropic-version", "2023-06-01");
                                        }
                                    }
                                } else if !route_key.is_empty() {
                                    if wire == Wire::Messages {
                                        builder = builder.header("x-api-key", &route_key);
                                        if !headers.contains_key("anthropic-version") {
                                            builder = builder.header("anthropic-version", "2023-06-01")
                                        }
                                    } else {
                                        builder = builder.bearer_auth(&route_key)
                                    }
                                }
                                if let Some(account_id) = &account_id {
                                    builder = builder.header("ChatGPT-Account-Id", account_id);
                                }
                                for (name, value) in &buddy_identity_headers {
                                    builder = builder.header(name.as_str(), value.as_str());
                                }
                            }
                            let bridge_timeout = image_bridge
                                .then(|| {
                                    let first =
                                        app.settings.stream_start_timeout().or(timers.request);
                                    match (first, timers.request) {
                                        (Some(a), Some(b)) => Some(a.min(b)),
                                        (a, b) => a.or(b),
                                    }
                                })
                                .flatten();
                            let request_timeout = if image_bridge {
                                bridge_timeout
                            } else {
                                timers.request
                            };
                            if let Some(timeout) = request_timeout {
                                builder = builder.timeout(timeout);
                            }
                            let mut workbuddy_paid_retry_request = if buddy_chat_send
                                && !workbuddy_paid_retry_used
                                && workbuddy::auto_paid_fallback_enabled(
                                    &app.settings,
                                    buddy == Some(crate::workbuddy::GLOBAL),
                                )
                                && let Some(prepared_body) = buddy_prepared_body.clone()
                                && workbuddy_paid_fallback_target(
                                    &app,
                                    route,
                                    buddy.unwrap_or(crate::workbuddy::CN),
                                    translated["model"].as_str().unwrap_or(upstream_model),
                                )
                                .is_some()
                            {
                                builder
                                    .try_clone()
                                    .map(|request| (request, prepared_body))
                            } else {
                                None
                            };
                            let timeout = if image_bridge {
                                bridge_timeout
                            } else {
                                timers.start_limit()
                            };
                            let deadline =
                                timeout.map(|duration| tokio::time::Instant::now() + duration);
                            if exact_chat_model && !upstream_stream {
                                return (StatusCode::BAD_GATEWAY, "Assistant requires upstream streaming").into_response();
                            }
                            request_attempt.sending(upstream_stream);
                            let mut up = match with_deadline(deadline, builder.send()).await {
                                Ok(Ok(up)) => up,
                                error => {
                                    record_repair(false);
                                    app.affinity.clear(
                                        &app.settings,
                                        affinity_session.as_deref(),
                                        name,
                                        &route.id,
                                    );
                                    let timed_out = match &error {
                                        Err(_) => true,
                                        Ok(Err(error)) => error.is_timeout(),
                                        Ok(Ok(_)) => false,
                                    };
                                    let group_deployments = cfg.group_deployment_count(&route.name);
                                    let verdict = if !native_operation && !search {
                                        Some(recovery::record(
                                            &app.settings,
                                            route,
                                            if timed_out {
                                                recovery::Failure::StreamStart {
                                                    heavy: timers.is_heavy(),
                                                    kind: if streaming {
                                                        recovery::StreamStartKind::Dispatch
                                                    } else {
                                                        recovery::StreamStartKind::NonTimeout
                                                    },
                                                }
                                            } else {
                                                recovery::Failure::Unreachable
                                            },
                                            compact,
                                            group_deployments,
                                            Some(&recovery::CooldownTrace {
                                                activity: &app.activity,
                                                body: &client_body,
                                                exception: None,
                                            }),
                                        ))
                                    } else {
                                        None
                                    };
                                    last = Some(if timed_out && (streaming || image_bridge) {
                                        timers.start_timeout();
                                        app.activity.record("route-trace",json!({"model":name,"order":route.order,"status":504,"reason":"upstream_stream_start_timeout"}));
                                        local_stream_timeout((StatusCode::GATEWAY_TIMEOUT,Json(json!({"error":{"type":"api_error","code":"upstream_stream_start_timeout","message":"Upstream response timeout"}}))).into_response())
                                    } else if timed_out {
                                        (StatusCode::GATEWAY_TIMEOUT, "Upstream response timeout")
                                            .into_response()
                                    } else {
                                        (StatusCode::BAD_GATEWAY, "Upstream connection failed")
                                            .into_response()
                                    });
                                    if verdict.is_some_and(recovery::Policy::is_error) {
                                        return last.take().unwrap();
                                    }
                                    if same_retries_left > 0 {
                                        same_retries_left -= 1;
                                        continue;
                                    }
                                    break;
                                }
                            };
                            request_attempt.received_headers();
                            let mut status = up.status();
                            app.activity.record("route-trace",json!({"model":name,"order":route.order,"protocol":format!("{wire:?}"),"status":status.as_u16()}));
                            let mut up_headers = up.headers().clone();
                            let mut consumed_error_body = None;
                            let mut checked_json = None;
                            let mime = up_headers.get("content-type").and_then(|v| v.to_str().ok())
                                .unwrap_or_default().split(';').next().unwrap_or_default().trim();
                            let sse = mime.eq_ignore_ascii_case("text/event-stream");
                            if sse {
                                request_attempt.response_format("sse");
                            } else if mime.eq_ignore_ascii_case("application/json") {
                                request_attempt.response_format("json");
                            }
                            if collect_stream && status.is_success() && sse {
                                up_headers.insert("content-type", axum::http::HeaderValue::from_static("application/json"));
                                match auto_stream::read(&mut up, wire, deadline, timers.gap(), &request_attempt, buddy_chat_send).await {
                                    Ok(bytes) => checked_json = Some(Ok(bytes)),
                                    Err((code, bytes)) => {
                                        status = code;
                                        consumed_error_body = Some(bytes);
                                    }
                                }
                            }
                            if hedge_messages && !internal_followup && !is_stream && status.is_success() && wire == Wire::Messages {
                                // A successful header cannot settle the race or update affinity.
                                let bytes = match checked_json.take() {
                                    Some(bytes) => bytes,
                                    None => read_response_bytes(&mut up).await,
                                };
                                if bytes.as_ref().ok().is_some_and(|body| hedge::complete_message(body)) {
                                    checked_json = Some(bytes);
                                } else {
                                    status = StatusCode::BAD_GATEWAY;
                                    consumed_error_body = Some(axum::body::Bytes::from_static(
                                        br#"{"error":{"type":"api_error","message":"Incomplete upstream Messages response"}}"#,
                                    ));
                                }
                            }
                            if status.is_success() && !is_stream && !direct && !native_operation
                                && matches!(operation, "chat/completions" | "responses")
                                && native_gemini.is_none()
                                && up_headers.get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|s| s.contains("application/json"))
                            {
                                let bytes = match checked_json.take() {
                                    Some(bytes) => bytes,
                                    None => read_response_bytes(&mut up).await,
                                };
                                if let Ok(data) = &bytes
                                    && let Ok(value) = serde_json::from_slice::<Value>(data)
                                    && let Some(reason) = stream::rejected_answer(&value)
                                {
                                    reason.record(&app, &thinking_trace_context, &value);
                                    status = StatusCode::BAD_GATEWAY;
                                    consumed_error_body = Some(axum::body::Bytes::from(json!({"error":{
                                        "type":"api_error", "code":"502", "message":reason.message(&value)
                                    }}).to_string()));
                                } else {
                                    checked_json = Some(bytes);
                                }
                            }
                            if !status.is_success()
                                && !image_bridge
                                && !media
                                && !direct
                                && !native_operation
                                && !route_image_only
                                && !video
                                && !route.video()
                                && !route.audio
                                && !search
                            {
                                if consumed_error_body.is_none() {
                                    let bytes = match read_response_bytes(&mut up).await {
                                        Ok(bytes) => bytes,
                                        Err(error) => {
                                            return if error.is_timeout() {
                                                (
                                                    StatusCode::GATEWAY_TIMEOUT,
                                                    "Upstream response timeout",
                                                )
                                                    .into_response()
                                            } else {
                                                (
                                                    StatusCode::BAD_GATEWAY,
                                                    "Upstream response interrupted",
                                                )
                                                    .into_response()
                                            };
                                        }
                                    };
                                    consumed_error_body = Some(bytes);
                                }
                                let paid_retry = if !workbuddy_paid_retry_used
                                    && buddy_chat_send
                                    && workbuddy::is_paid_fallback_6004(
                                        status.as_u16(),
                                        consumed_error_body.as_deref().unwrap_or_default(),
                                    )
                                    && workbuddy::auto_paid_fallback_enabled(
                                        &app.settings,
                                        buddy == Some(crate::workbuddy::GLOBAL),
                                    )
                                {
                                    let free_id = translated["model"]
                                        .as_str()
                                        .unwrap_or(upstream_model)
                                        .trim()
                                        .to_owned();
                                    workbuddy_paid_fallback_target(
                                        &app,
                                        route,
                                        buddy.unwrap_or(crate::workbuddy::CN),
                                        &free_id,
                                    )
                                    .map(|paid_id| (free_id, paid_id))
                                } else {
                                    None
                                };
                                if let Some((free_id, paid_id)) = paid_retry
                                    && let Some((paid_request, mut paid_body)) =
                                        workbuddy_paid_retry_request.take()
                                {
                                    workbuddy_paid_retry_used = true;
                                    workbuddy_paid_retry_active = true;
                                    if let Some(object) = paid_body.as_object_mut() {
                                        object.insert("model".into(), json!(paid_id));
                                    }
                                    let paid_body_bytes = serde_json::to_vec(&paid_body)
                                        .expect("JSON value always serializes");
                                    consumed_error_body = None;
                                    checked_json = None;
                                    request_attempt.set_upstream_model(&paid_id);
                                    request_attempt.sending(upstream_stream);
                                    app.activity.record(
                                        "route-trace",
                                        json!({
                                            "event":"workbuddy_paid_fallback_start",
                                            "model":name,
                                            "deployment_id":route.id,
                                            "deployment_order":route.order,
                                            "route_key":route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "account_ref":route.info.get("x-young-router-account-ref").cloned().unwrap_or(Value::Null),
                                            "api_key_name":route.info.get("api_key_name").cloned().unwrap_or(Value::Null),
                                            "freeId":free_id,
                                            "paidId":paid_id,
                                            "free_id":free_id,
                                            "paid_id":paid_id,
                                            "attempt":2,
                                            "attempts":2,
                                        }),
                                    );
                                    match with_deadline(deadline, paid_request.body(paid_body_bytes).send()).await {
                                        Ok(Ok(mut paid_up)) => {
                                            status = paid_up.status();
                                            up_headers = paid_up.headers().clone();
                                            request_attempt.received_headers();
                                            app.activity.record(
                                                "route-trace",
                                                json!({"event":"workbuddy_paid_fallback_response","model":name,"deployment_id":route.id,"freeId":free_id,"paidId":paid_id,"status":status.as_u16()}),
                                            );
                                            let paid_mime = up_headers
                                                .get("content-type")
                                                .and_then(|value| value.to_str().ok())
                                                .unwrap_or_default()
                                                .split(';')
                                                .next()
                                                .unwrap_or_default()
                                                .trim();
                                            let paid_sse = paid_mime.eq_ignore_ascii_case("text/event-stream");
                                            if paid_sse {
                                                request_attempt.response_format("sse");
                                            } else if paid_mime.eq_ignore_ascii_case("application/json") {
                                                request_attempt.response_format("json");
                                            }
                                            if collect_stream && status.is_success() && paid_sse {
                                                up_headers.insert(
                                                    "content-type",
                                                    axum::http::HeaderValue::from_static("application/json"),
                                                );
                                                match auto_stream::read(
                                                    &mut paid_up,
                                                    wire,
                                                    deadline,
                                                    timers.gap(),
                                                    &request_attempt,
                                                    buddy_chat_send,
                                                )
                                                .await
                                                {
                                                    Ok(bytes) => checked_json = Some(Ok(bytes)),
                                                    Err((code, bytes)) => {
                                                        status = code;
                                                        consumed_error_body = Some(bytes);
                                                    }
                                                }
                                            }
                                            if status.is_success() {
                                                workbuddy_paid_notice = Some(workbuddy::paid_fallback_notice(
                                                    &free_id,
                                                    &paid_id,
                                                ));
                                            } else if consumed_error_body.is_none() {
                                                match read_response_bytes(&mut paid_up).await {
                                                    Ok(bytes) => consumed_error_body = Some(bytes),
                                                    Err(error) => {
                                                        status = if error.is_timeout() {
                                                            StatusCode::GATEWAY_TIMEOUT
                                                        } else {
                                                            StatusCode::BAD_GATEWAY
                                                        };
                                                        consumed_error_body = Some(axum::body::Bytes::from_static(
                                                            br#"{"error":{"type":"api_error","message":"Upstream paid fallback response interrupted"}}"#,
                                                        ));
                                                    }
                                                }
                                            }
                                            up = paid_up;
                                        }
                                        Ok(Err(error)) => {
                                            status = if error.is_timeout() {
                                                StatusCode::GATEWAY_TIMEOUT
                                            } else {
                                                StatusCode::BAD_GATEWAY
                                            };
                                            consumed_error_body = Some(axum::body::Bytes::from_static(
                                                br#"{"error":{"type":"api_error","message":"Upstream paid fallback request failed"}}"#,
                                            ));
                                        }
                                        Err(_) => {
                                            status = StatusCode::GATEWAY_TIMEOUT;
                                            consumed_error_body = Some(axum::body::Bytes::from_static(
                                                br#"{"error":{"type":"api_error","message":"Upstream paid fallback request timed out"}}"#,
                                            ));
                                        }
                                    }
                                }
                                let bytes = consumed_error_body.as_deref().unwrap_or_default();
                                if !upstream_session_renewed
                                    && crate::responses_request::session_turn_limit_error(status.as_u16(), bytes)
                                    && let Some((session, original)) = session_cache_key
                                    && let Some(attempted) = translated["prompt_cache_key"].as_str()
                                {
                                    if app.affinity.renew_upstream_cache_key(session, name, &route.id, original, attempted).is_err() {
                                        return (StatusCode::INTERNAL_SERVER_ERROR, "Upstream session could not be renewed").into_response();
                                    }
                                    upstream_session_renewed = true;
                                    app.activity.record("route-trace", codex_contract::route_trace(&client_body, "responses_session_renewed", json!({
                                        "deployment_id":route.id, "deployment_order":route.order, "reason":"session_turn_limit"
                                    })));
                                    continue;
                                }
                                // A channel-gate refusal earns one rescue on the
                                // same route: every system opening moves behind
                                // the neutral head, whatever it opens with.
                                if buddy_chat_send
                                    && !workbuddy_channel_gate_retried
                                    && status.as_u16() == 400
                                    && workbuddy::channel_gate_refusal(&String::from_utf8_lossy(bytes))
                                    && let Some(rescued) = workbuddy::force_system_head(&translated)
                                {
                                    workbuddy_channel_gate_retried = true;
                                    workbuddy_channel_retry = Some(rescued);
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "workbuddy_channel_gate_rescue_start",
                                            json!({
                                                "deployment_id": route.id,
                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                                if learned == Some(wire) && wire != client_wire {
                                    forget_protocol_fallback(&app.settings, route, client_wire);
                                }
                                let status_code = status.as_u16();
                                if let Some(mode) = reasoning_compat_active_mode.take() {
                                    let current_exception =
                                        trace_details::exception(route, wire, status_code, bytes);
                                    let original_exception = reasoning_compat_original_exception
                                        .clone()
                                        .unwrap_or_else(|| current_exception.clone());
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "reasoning_parameters_compat_retry_error",
                                            json!({
                                                "deployment_id": route.id,
                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                "mode": mode,
                                                "original_exception": original_exception,
                                                "exception": current_exception,
                                            }),
                                        ),
                                    );
                                }
                                if !reasoning_compat_finished
                                    && reasoning_compat_original_exception.is_none()
                                    && reasoning_compat_candidates.is_empty()
                                {
                                    let text = String::from_utf8_lossy(bytes);
                                    let gemini_model = route_body
                                        .get("model")
                                        .and_then(Value::as_str)
                                        .is_some_and(|model| {
                                            model.to_ascii_lowercase().contains("gemini")
                                        })
                                        || upstream_model.to_ascii_lowercase().contains("gemini");
                                    let candidates = reasoning_mapping::reasoning_parameters_compat_retry_candidates(
                                        status_code,
                                        &text,
                                        &route_body,
                                        gemini_model,
                                        route_reasoning_policy.as_ref(),
                                    );
                                    if candidates.is_empty() {
                                        reasoning_compat_finished = true;
                                    } else {
                                        reasoning_compat_original_exception =
                                            Some(trace_details::exception(
                                                route,
                                                wire,
                                                status_code,
                                                bytes,
                                            ));
                                        reasoning_compat_candidates.extend(candidates);
                                    }
                                }
                                if let Some(candidate) = reasoning_compat_candidates.pop_front() {
                                    let mode = candidate.mode;
                                    let original_exception = reasoning_compat_original_exception
                                        .clone()
                                        .unwrap_or(Value::Null);
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "reasoning_parameters_compat_retry_start",
                                            json!({
                                                "deployment_id": route.id,
                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                "mode": mode,
                                                "exception": original_exception,
                                            }),
                                        ),
                                    );
                                    reasoning_compat_active_mode = Some(mode);
                                    reasoning_compat_body = Some(candidate.body);
                                    continue;
                                }
                                if reasoning_compat_original_exception.is_some()
                                    && reasoning_compat_active_mode.is_none()
                                {
                                    reasoning_compat_body = Some(route_body.clone());
                                }
                            }
                            if retry_state.reasoning_replay_retried && status.is_success() {
                                let expires_at = reasoning_replay_key
                                    .as_deref()
                                    .map(|key| reasoning_replay::record_required(&app, key));
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "responses_reasoning_text_replay_recorded",
                                        json!({
                                            "model":name,
                                            "order":route.order,
                                            "deployment_id":route.id,
                                            "route_key":route.info["route_key"].as_str(),
                                            "cache_key":reasoning_replay_key.as_deref(),
                                            "ttl_seconds":reasoning_replay::REQUIREMENT_TTL_SECONDS,
                                            "expires_at":expires_at
                                        }),
                                    ),
                                );
                            }
                            if retry_state.thinking_signature_retried {
                                if let Some((ttl_seconds, expires_at, record_status)) =
                                    signature_key.as_deref().map(|key| {
                                        thinking_signature_replay::record(
                                            &app,
                                            key,
                                            status.is_success(),
                                        )
                                    })
                                {
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "thinking_signature_replay_recorded",
                                            json!({
                                                "model":name,
                                                "order":route.order,
                                                "deployment_id":route.id,
                                                "route_key":route.info["route_key"].as_str(),
                                                "cache_key":signature_key.as_deref(),
                                                "status":record_status,
                                                "ttl_seconds":ttl_seconds,
                                                "expires_at":expires_at
                                            }),
                                        ),
                                    );
                                }
                            }
                            let thinking_candidate = thinking_route
                                && !retrying_thinking
                                && requirement.is_none()
                                && status == StatusCode::BAD_REQUEST;
                            let mut prefix = Vec::new();
                            let mut frame_start = 0;
                            let mut antigravity_ready = false;
                            let mut antigravity_validation = None;
                            if is_stream
                                && status.is_success()
                                && !route_recovery_poll_attempt_body(&client_body)
                                && up_headers
                                    .get("content-type")
                                    .and_then(|h| h.to_str().ok())
                                    .is_some_and(|v| v.contains("text/event-stream"))
                            {
                                let antigravity_tool_request = client_wire == Wire::Chat
                                    && operation == "chat/completions"
                                    && antigravity::is_bridge_tool_request(&headers, &client_body);
                                if antigravity_tool_request {
                                    let bridge = (wire != Wire::Chat || legacy).then(|| {
                                        crate::wire_response::Bridge::new(
                                            wire,
                                            client_wire,
                                            route.name.clone(),
                                        )
                                        .stream_usage(
                                            client_body["stream_options"]["include_usage"]
                                                .as_bool(),
                                        )
                                        .legacy(legacy)
                                    });
                                    let outcome = read_antigravity_prefix(
                                        &mut up,
                                        std::mem::take(&mut prefix),
                                        deadline,
                                        timers.gap(),
                                        bridge,
                                        &client_body,
                                    )
                                    .await;
                                    match outcome {
                                        AntigravityOutcome::Ready(bytes) => {
                                            prefix = bytes;
                                            antigravity_ready = true;
                                            antigravity_validation = Some(
                                                antigravity::StreamValidation::new(&client_body),
                                            );
                                        }
                                        AntigravityOutcome::Complete(bytes) => {
                                            record_repair(true);
                                            recovery::clear(
                                                &app.settings,
                                                &cfg.routes,
                                                route,
                                                Some(&recovery::CooldownTrace {
                                                    activity: &app.activity,
                                                    body: &client_body,
                                                    exception: None,
                                                }),
                                            );
                                            if session_replay_shortened {
                                                replay::forget_too_large(
                                                    &app.settings,
                                                    affinity_session.as_deref(),
                                                    name,
                                                );
                                            }
                                            let mut response = Response::builder().status(status);
                                            for (key, value) in &up_headers {
                                                if !matches!(
                                                    key.as_str(),
                                                    "set-cookie"
                                                        | "transfer-encoding"
                                                        | "content-length"
                                                        | "connection"
                                                        | "keep-alive"
                                                ) {
                                                    response = response.header(key, value);
                                                }
                                            }
                                            return response
                                                .body(Body::from(bytes))
                                                .unwrap_or_else(|_| {
                                                    StatusCode::BAD_GATEWAY.into_response()
                                                });
                                        }
                                        AntigravityOutcome::Failure(failure) => {
                                            record_repair(false);
                                            app.affinity.clear(
                                                &app.settings,
                                                affinity_session.as_deref(),
                                                name,
                                                &route.id,
                                            );
                                            let (code, reason, status): (String, String, StatusCode) =
                                            match &failure {
                                            AntigravityFailure::StartTimeout => (
                                                "upstream_stream_start_timeout".into(),
                                                "Upstream first frame timeout".into(),
                                                StatusCode::GATEWAY_TIMEOUT,
                                            ),
                                            AntigravityFailure::IdleTimeout => (
                                                "stream_idle_timeout".into(),
                                                "Mothaw stream idle timeout".into(),
                                                StatusCode::GATEWAY_TIMEOUT,
                                            ),
                                            AntigravityFailure::Incomplete => (
                                                "upstream_stream_interrupted".into(),
                                                "Upstream stream ended before a terminal finish_reason"
                                                    .into(),
                                                StatusCode::SERVICE_UNAVAILABLE,
                                            ),
                                            AntigravityFailure::Upstream(message) => (
                                                "upstream_stream_error".into(),
                                                message.clone(),
                                                StatusCode::BAD_GATEWAY,
                                            ),
                                            AntigravityFailure::Invalid(message) => (
                                                "antigravity_invalid_completion".into(),
                                                message.clone(),
                                                StatusCode::BAD_GATEWAY,
                                            ),
                                            AntigravityFailure::Transport(message) => (
                                                "upstream_stream_interrupted".into(),
                                                message.clone(),
                                                StatusCode::BAD_GATEWAY,
                                            ),
                                            AntigravityFailure::EmptyCompletion(_) => (
                                                "upstream_stream_incomplete".into(),
                                                format!("{name} ended this answer without adding any text. Send the message again or choose another model route."),
                                                StatusCode::SERVICE_UNAVAILABLE,
                                            ),
                                        };
                                            if let AntigravityFailure::EmptyCompletion(count) =
                                                &failure
                                            {
                                                app.activity.record("route-trace", json!({"event":"empty_chat_completion","model":name,"order":route.order,"chunks":count}));
                                            }
                                            let mark_local_timeout = matches!(
                                                &failure,
                                                AntigravityFailure::StartTimeout
                                                    | AntigravityFailure::IdleTimeout
                                            );
                                            let verdict = if search {
                                                None
                                            } else {
                                                let group_deployments =
                                                    cfg.group_deployment_count(&route.name);
                                                let local_timeout = matches!(
                                                    &failure,
                                                    AntigravityFailure::StartTimeout
                                                );
                                                Some(match failure {
                                                    AntigravityFailure::StartTimeout
                                                    | AntigravityFailure::Transport(_) => {
                                                        timers.start_timeout();
                                                        recovery::record(
                                                            &app.settings,
                                                            route,
                                                            recovery::Failure::StreamStart {
                                                                heavy: timers.is_heavy(),
                                                                kind: if local_timeout {
                                                                    recovery::StreamStartKind::FirstFrame
                                                                } else {
                                                                    recovery::StreamStartKind::NonTimeout
                                                                },
                                                            },
                                                            compact,
                                                            group_deployments,
                                                            Some(&recovery::CooldownTrace {
                                                                activity: &app.activity,
                                                                body: &client_body,
                                                                exception: None,
                                                            }),
                                                        )
                                                    }
                                                    AntigravityFailure::IdleTimeout => recovery::record(
                                                        &app.settings, route, recovery::Failure::StreamIdle,
                                                        compact, group_deployments,
                                                        Some(&recovery::CooldownTrace {
                                                            activity: &app.activity, body: &client_body, exception: None,
                                                        }),
                                                    ),
                                                    AntigravityFailure::Incomplete
                                                    | AntigravityFailure::Upstream(_)
                                                    | AntigravityFailure::Invalid(_) => {
                                                        recovery::record(
                                                            &app.settings,
                                                            route,
                                                            recovery::Failure::Server,
                                                            compact,
                                                            group_deployments,
                                                            Some(&recovery::CooldownTrace {
                                                                activity: &app.activity,
                                                                body: &client_body,
                                                                exception: None,
                                                            }),
                                                        )
                                                    }
                                                    AntigravityFailure::EmptyCompletion(_) => {
                                                        recovery::record(
                                                            &app.settings,
                                                            route,
                                                            recovery::Failure::EmptyCompletion,
                                                            compact,
                                                            group_deployments,
                                                            Some(&recovery::CooldownTrace {
                                                                activity: &app.activity,
                                                                body: &client_body,
                                                                exception: None,
                                                            }),
                                                        )
                                                    }
                                                })
                                            };
                                            app.activity.record("route-trace",json!({"model":name,"order":route.order,"status":status.as_u16(),"reason":code}));
                                            let mut outcome_response = (
                                            status,
                                            Json(json!({"error":{"type":"api_error","code":code,"message":reason}})),
                                        )
                                            .into_response();
                                            if mark_local_timeout {
                                                outcome_response =
                                                    local_stream_timeout(outcome_response);
                                            }
                                            last = Some(outcome_response);
                                            if verdict.is_some_and(recovery::Policy::is_error) {
                                                return last.take().unwrap();
                                            }
                                            break;
                                        }
                                    }
                                }
                                if antigravity_ready {
                                    // The first meaningful frame is already buffered;
                                    // the normal delivery path now streams it and the rest.
                                } else {
                                    if client_wire == Wire::Responses
                                        && let Some(state) = announced_response_slot.as_ref()
                                    {
                                        state.lock().unwrap().reach_announcement_point();
                                    }
                                    let allow_reasoning = client_wire == Wire::Responses
                                        && replay::allows_public_reasoning(&client_body);
                                    let mut opening_idle_timeout = false;
                                    let mut chat_idle_deadline: Option<tokio::time::Instant> = None;
                                    let mut start_frames = 0usize;
                                    let mut first = with_deadline(deadline, async {
                                        loop {
                                            let chunk = if let Some(idle_deadline) =
                                                chat_idle_deadline
                                            {
                                                match with_deadline(Some(idle_deadline), up.chunk())
                                                    .await
                                                {
                                                    Ok(result) => result?,
                                                    Err(_) => {
                                                        opening_idle_timeout = true;
                                                        return Ok(None);
                                                    }
                                                }
                                            } else {
                                                up.chunk().await?
                                            };
                                            let Some(chunk) = chunk else {
                                                return Ok::<
                                                    Option<replay::StartFrame>,
                                                    reqwest::Error,
                                                >(
                                                    None
                                                );
                                            };
                                            if prefix.is_empty() && !chunk.is_empty() {
                                                request_attempt.received_first_chunk();
                                            }
                                            request_attempt.observe_upstream_bytes(&chunk);
                                            prefix.extend_from_slice(&chunk);
                                            while let Some((len, separator)) =
                                                sse_separator(&prefix[frame_start..])
                                            {
                                                let frame = &prefix[frame_start..frame_start + len];
                                                let start = if native_gemini.is_some() {
                                                    if stream::has_data(frame) {
                                                        replay::StartFrame::Visible
                                                    } else {
                                                        replay::StartFrame::Continue
                                                    }
                                                } else if wire == Wire::Responses {
                                                    replay::responses_start_frame_for(
                                                        frame,
                                                        allow_reasoning,
                                                        client_wire == Wire::Responses,
                                                        codex_request && timers.is_heavy(),
                                                    )
                                                } else if wire == Wire::Chat {
                                                    if raw_sse_is_done(frame)
                                                        || meaningful_chat_frame(frame)
                                                        || stream_error_message(&[frame.to_vec()])
                                                            .is_some()
                                                    {
                                                        replay::StartFrame::Visible
                                                    } else {
                                                        replay::StartFrame::Continue
                                                    }
                                                } else if hedge_messages && wire == Wire::Messages
                                                    && hedge::messages_opening(frame)
                                                {
                                                    frame_start += len + separator;
                                                    continue;
                                                } else if stream::has_data(frame) {
                                                    replay::StartFrame::Visible
                                                } else {
                                                    replay::StartFrame::Continue
                                                };
                                                frame_start += len + separator;
                                                if start != replay::StartFrame::Continue {
                                                    return Ok(Some(start));
                                                }
                                                if wire != Wire::Chat
                                                    && (wire == Wire::Responses
                                                        || stream::has_data(frame))
                                                {
                                                    start_frames += 1;
                                                    if start_frames >= 20 {
                                                        return Ok(Some(
                                                            replay::StartFrame::Released,
                                                        ));
                                                    }
                                                }
                                            }
                                            if wire == Wire::Chat && chat_idle_deadline.is_none() {
                                                chat_idle_deadline = timers
                                                    .gap()
                                                    .map(|gap| tokio::time::Instant::now() + gap);
                                            }
                                            if prefix.len() > 16 * 1024 * 1024 {
                                                return Ok(None);
                                            }
                                        }
                                    })
                                    .await;
                                    if matches!(
                                        first,
                                        Ok(Ok(Some(replay::StartFrame::OpeningSummary)))
                                    ) {
                                        use streaming_recovery::OpeningSummary;
                                        match streaming_recovery::guard_opening_summary(
                                            &app,
                                            &client_body,
                                            &mut up,
                                            &mut prefix,
                                            frame_start,
                                        )
                                        .await
                                        {
                                            Ok(OpeningSummary::Release) => {}
                                            Ok(OpeningSummary::End) => first = Ok(Ok(None)),
                                            Err(error) => first = Ok(Err(error)),
                                            Ok(OpeningSummary::Failure(code, bytes)) => {
                                                // Reuse the regular deployment failure and cooldown path.
                                                status = code;
                                                consumed_error_body = Some(bytes);
                                                up_headers.insert(
                                                    "content-type",
                                                    axum::http::HeaderValue::from_static(
                                                        "application/json",
                                                    ),
                                                );
                                                first = Ok(Ok(None));
                                            }
                                        }
                                    }
                                    if matches!(first, Ok(Ok(Some(replay::StartFrame::ItemCap))))
                                        && !audio_compaction
                                    {
                                        if replay::replay_is_heavy(&client_body) {
                                            replay::remember_too_large(
                                                &app.settings,
                                                affinity_session.as_deref(),
                                                name,
                                            );
                                        }
                                        if !replay_elided
                                            && let Some(rewritten) =
                                                replay::reasoning_elision_fallback(
                                                    &client_body,
                                                    replay::keep(&app.settings),
                                                    replay::enabled(&app.settings),
                                                    true,
                                                    false,
                                                )
                                        {
                                            app.activity.record(
                                                "route-trace",
                                                codex_contract::route_trace(
                                                    &client_body,
                                                    "responses_reasoning_elision_fallback_start",
                                                    json!({
                                                        "deployment_id": route.id,
                                                        "deployment_order": route.order,
                                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                        "before_items": client_body["input"].as_array().map_or(0, Vec::len),
                                                        "after_items": rewritten["input"].as_array().map_or(0, Vec::len),
                                                        "kept_reasoning": replay::keep(&app.settings),
                                                        "exception": {"reason": "upstream_input_item_limit"},
                                                    }),
                                                ),
                                            );
                                            client_body = rewritten;
                                            replay_elided = true;
                                            session_replay_shortened = true;
                                            continue;
                                        }
                                    }
                                    // Port of `_with_responses_context_truncation_fallback_stream`
                                    // for refusals already visible in the start buffer.  The
                                    // selected route and held slot are reused; visible output
                                    // is delivered before this branch and therefore is never
                                    // replayed.
                                    if wire == Wire::Responses
                                        && client_wire == Wire::Responses
                                        && status.is_success()
                                        && !audio_compaction
                                        && crate::responses_request::request_can_attempt_responses_context_truncation_fallback(
                                            &client_body,
                                        )
                                        && !context_truncation_stream_fallback_used
                                        && (matches!(first, Ok(Ok(Some(replay::StartFrame::ContextSizeError))))
                                            || matches!(first, Ok(Ok(Some(replay::StartFrame::ItemCap)))))
                                        && (matches!(first, Ok(Ok(Some(replay::StartFrame::ItemCap))))
                                            || crate::responses_request::responses_context_truncation_fallback_body(
                                                &client_body,
                                                &String::from_utf8_lossy(&prefix),
                                                audio_compaction,
                                            )
                                            .is_some())
                                    {
                                        let error_text = String::from_utf8_lossy(&prefix).to_string();
                                        let is_item_cap = matches!(first, Ok(Ok(Some(replay::StartFrame::ItemCap))));
                                        let attempts_before =
                                            crate::responses_request::responses_context_truncation_attempts(
                                                &client_body,
                                            );
                                        let mut retry_body = replay::reasoning_elision_fallback(
                                            &client_body,
                                            replay::keep(&app.settings),
                                            replay::enabled(&app.settings),
                                            is_item_cap,
                                            !is_item_cap,
                                        );
                                        if retry_body.is_none() {
                                            retry_body = crate::responses_request::responses_context_truncation_fallback_body(
                                                &client_body,
                                                &error_text,
                                                audio_compaction,
                                            );
                                        }
                                        if let Some(mut retry_body) = retry_body {
                                            let original_exception = json!({
                                                "status_code": status.as_u16(),
                                                "reason": if is_item_cap { "upstream_input_item_limit" } else { "context-size-refused" },
                                                "message": error_text.chars().take(400).collect::<String>(),
                                            });
                                            responses_context_truncation_fallback_original_exception =
                                                Some(original_exception.clone());
                                            if !is_item_cap
                                                && client_body
                                                    .get(crate::responses_request::REPLAY_REASONING_ELIDED_KEY)
                                                    .and_then(Value::as_bool)
                                                    != Some(true)
                                            {
                                                context_window::retry_for_refusal(
                                                    &mut retry_body,
                                                    &error_text,
                                                    attempts_before,
                                                );
                                            }
                                            client_body = retry_body.clone();
                                            let retry_plan = if client_body
                                                .get(crate::responses_request::REPLAY_REASONING_ELIDED_KEY)
                                                .and_then(Value::as_bool)
                                                == Some(true)
                                            {
                                                "reasoning_elision"
                                            } else {
                                                "truncation_auto"
                                            };
                                            let attempt =
                                                crate::responses_request::responses_context_truncation_attempts(&client_body);
                                            app.activity.record(
                                                "route-trace",
                                                codex_contract::route_trace(
                                                    &client_body,
                                                    "responses_context_truncation_fallback_start",
                                                    json!({
                                                        "model": name,
                                                        "deployment_id": route.id,
                                                        "deployment_order": route.order,
                                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                        "attempt": attempt,
                                                        "fallback": retry_plan,
                                                        "exception": original_exception,
                                                    }),
                                                ),
                                            );
                                            // No byte has reached the client: the
                                            // pre-answer prefix is still local.
                                            // Repeat this selected route once with
                                            // the repaired body and its held slot.
                                            context_truncation_stream_fallback_used = true;
                                            drop(up);
                                            continue 'candidate;
                                        }
                                    }
                                    if matches!(
                                        first,
                                        Ok(Ok(Some(replay::StartFrame::EmptyTerminal)))
                                    ) {
                                        record_repair(false);
                                        app.affinity.clear(
                                            &app.settings,
                                            affinity_session.as_deref(),
                                            name,
                                            &route.id,
                                        );
                                        last = Some((StatusCode::BAD_GATEWAY,Json(json!({"error":{"message":"Upstream response ended without a deliverable answer","type":"api_error","code":"upstream_stream_interrupted"}}))).into_response());
                                        if same_retries_left > 0 {
                                            same_retries_left -= 1;
                                            continue;
                                        }
                                        break;
                                    }
                                    if !matches!(first, Ok(Ok(Some(_)))) {
                                        record_repair(false);
                                        app.affinity.clear(
                                            &app.settings,
                                            affinity_session.as_deref(),
                                            name,
                                            &route.id,
                                        );
                                        let timed_out = match &first {
                                            Err(_) => true,
                                            Ok(Err(error)) => error.is_timeout(),
                                            Ok(Ok(Some(_))) | Ok(Ok(None)) => false,
                                        } || opening_idle_timeout;
                                        let route_cut = matches!(
                                            &first,
                                            Ok(Err(error)) if stream::stream_read_error_is_route_cut(error)
                                        );
                                        let route_cut_exception = route_cut.then(|| {
                                            let text = match &first {
                                                Ok(Err(error)) => {
                                                    stream::stream_read_error_chain_text(error)
                                                }
                                                _ => String::new(),
                                            };
                                            let mut value = trace_details::exception(
                                                route,
                                                wire,
                                                0,
                                                text.as_bytes(),
                                            );
                                            if let Some(object) = value.as_object_mut() {
                                                object.insert(
                                                    "reason".into(),
                                                    json!("upstream-truncated-stream"),
                                                );
                                            }
                                            value
                                        });
                                        let verdict = if !search {
                                            let group_deployments =
                                                cfg.group_deployment_count(&route.name);
                                            Some(recovery::record(
                                                &app.settings,
                                                route,
                                                if opening_idle_timeout {
                                                    recovery::Failure::StreamIdle
                                                } else if route_cut {
                                                    recovery::Failure::RouteCut
                                                } else {
                                                    recovery::Failure::StreamStart {
                                                        heavy: timers.is_heavy(),
                                                        kind: if timed_out {
                                                            recovery::StreamStartKind::FirstFrame
                                                        } else {
                                                            recovery::StreamStartKind::NonTimeout
                                                        },
                                                    }
                                                },
                                                compact,
                                                group_deployments,
                                                Some(&recovery::CooldownTrace {
                                                    activity: &app.activity,
                                                    body: &client_body,
                                                    exception: route_cut_exception,
                                                }),
                                            ))
                                        } else {
                                            None
                                        };
                                        let (code, reason) = if opening_idle_timeout {
                                            (
                                                StatusCode::GATEWAY_TIMEOUT,
                                                "Mothaw stream idle timeout",
                                            )
                                        } else if timed_out {
                                            timers.start_timeout();
                                            (
                                                StatusCode::GATEWAY_TIMEOUT,
                                                "Upstream first frame timeout",
                                            )
                                        } else {
                                            (
                                                StatusCode::BAD_GATEWAY,
                                                "Upstream ended before first frame",
                                            )
                                        };
                                        app.activity.record("route-trace",json!({"model":name,"order":route.order,"status":code.as_u16(),"reason":reason}));
                                        let error_code = if opening_idle_timeout {
                                            "stream_idle_timeout"
                                        } else if timed_out {
                                            "upstream_stream_start_timeout"
                                        } else {
                                            "upstream_stream_interrupted"
                                        };
                                        let mut timeout_response = (
                                        code,
                                        Json(json!({"error":{"message":reason,"type":"api_error","code":error_code}})),
                                    )
                                        .into_response();
                                        if timed_out {
                                            timeout_response =
                                                local_stream_timeout(timeout_response);
                                        }
                                        last = Some(timeout_response);
                                        if verdict.is_some_and(recovery::Policy::is_error) {
                                            return last.take().unwrap();
                                        }
                                        if same_retries_left > 0 {
                                            same_retries_left -= 1;
                                            continue;
                                        }
                                        break;
                                    }
                                }
                            }
                            record_repair(status.is_success());
                            if !streaming
                                && !image_bridge
                                && matches!(operation, "images/generations" | "images/edits")
                                && matches!(status.as_u16(), 400 | 404 | 405 | 422)
                            {
                                if matches!(status.as_u16(), 400 | 422) {
                                    let headers = up.headers().clone();
                                    let Ok(bytes) = up.bytes().await else {
                                        return StatusCode::BAD_GATEWAY.into_response();
                                    };
                                    if !crate::media::image_refusal(&bytes) {
                                        let retry = crate::media::image_policy_refusal(&bytes)
                                            && (!candidates.is_empty() || !groups.is_empty());
                                        let mut result = (status, bytes).into_response();
                                        for key in ["content-type", "x-request-id", "retry-after"] {
                                            if let Some(v) = headers.get(key) {
                                                result.headers_mut().insert(key, v.clone());
                                            }
                                        }
                                        if retry {
                                            last = Some(result);
                                            break;
                                        }
                                        return result;
                                    }
                                }
                                image_bridge = true;
                                wire = if route.wire == Wire::Responses {
                                    Wire::Responses
                                } else {
                                    Wire::Chat
                                };
                                continue;
                            }
                            if image_bridge {
                                let Ok(bytes) = up.bytes().await else {
                                    return StatusCode::BAD_GATEWAY.into_response();
                                };
                                if !status.is_success() {
                                    return (status, [("content-type", "application/json")], bytes)
                                        .into_response();
                                }
                                let Ok(answer) = serde_json::from_slice::<Value>(&bytes) else {
                                    return StatusCode::BAD_GATEWAY.into_response();
                                };
                                if let Some(images) = crate::media::image_answer(&answer, wire) {
                                    let mut state = route.state.lock().unwrap();
                                    state.failed = 0;
                                    state.until = None;
                                    state.network_failure = false;
                                    state.cooldown_key = None;
                                    state.cooldown_scope = None;
                                    drop(state);
                                    recovery::clear(
                                        &app.settings,
                                        &cfg.routes,
                                        route,
                                        Some(&recovery::CooldownTrace {
                                            activity: &app.activity,
                                            body: &client_body,
                                            exception: None,
                                        }),
                                    );
                                    if session_replay_shortened {
                                        replay::forget_too_large(
                                            &app.settings,
                                            affinity_session.as_deref(),
                                            name,
                                        );
                                    }
                                    return Json(images).into_response();
                                }
                                return (StatusCode::BAD_REQUEST,Json(json!({"error":{"type":"invalid_request_error","message":"Upstream returned no image"}}))).into_response();
                            }
                            if !media
                                && !direct
                                && !native_operation
                                && !route_image_only
                                && !status.is_success()
                                && !retry_state.thinking_signature_retried
                                && signature_status.as_deref() != Some("declined")
                                && thinking_signature_replay::has_signed_thinking(&translated)
                            {
                                let bytes = if let Some(bytes) = consumed_error_body.clone() {
                                    bytes
                                } else {
                                    let Ok(bytes) = read_response_bytes(&mut up).await else {
                                        return StatusCode::BAD_GATEWAY.into_response();
                                    };
                                    bytes
                                };
                                consumed_error_body = Some(bytes.clone());
                                if !reasoning_replay::is_local_gateway_auth_rejection(&bytes)
                                    && thinking_signature_replay::retry_is_worth_it(
                                        status.as_u16(),
                                        &String::from_utf8_lossy(&bytes),
                                    )
                                    && let Some(repaired) =
                                        thinking_signature_replay::with_blanked_thinking_signatures(
                                            &translated,
                                        )
                                {
                                    retry_state.thinking_signature_retried = true;
                                    history_repairs.blank_signatures = true;
                                    retry_state.body = Some(repaired);
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "thinking_signature_replay_start",
                                            json!({
                                                "model":name,
                                                "order":route.order,
                                                "deployment_id":route.id,
                                                "route_key":route.info["route_key"].as_str(),
                                                "status":status.as_u16(),
                                                "exception":reasoning_replay::trace_exception(
                                                    status.as_u16(),
                                                    &bytes
                                                )
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                            }
                            if !media
                                && !direct
                                && !native_operation
                                && matches!(status.as_u16(), 400 | 413 | 422)
                                && (client_has_audio
                                    || (!replay_elided && replay::enabled(&app.settings))
                                    || (!forced_choice_retried
                                        && thinking::forced_choice_requested(&client_body))
                                    || context_window_known
                                    || (status == StatusCode::BAD_REQUEST
                                        && reasoning_replay_key.is_some()
                                        && !retry_state.reasoning_replay_retried)
                                    || (!retry_state.function_tool_schema_compat_retried
                                        && responses_tool_adapter
                                        && matches!(status.as_u16(), 400 | 422))
                                    || (!retry_state.xhigh_reasoning_compat_retried
                                        && status == StatusCode::BAD_REQUEST)
                                    || crate::responses_request::request_can_attempt_responses_context_truncation_fallback(&client_body))
                            {
                                let bytes = match consumed_error_body.take() {
                                    Some(bytes) => bytes,
                                    None => match read_response_bytes(&mut up).await {
                                        Ok(bytes) => bytes,
                                        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
                                    },
                                };
                                consumed_error_body = Some(bytes.clone());
                                if !retry_state.reasoning_replay_retried
                                    && reasoning_replay_key.is_some()
                                    && reasoning_replay::is_contract_error(status.as_u16(), &bytes)
                                    && let Some(repaired) =
                                        reasoning_replay::with_reasoning_text_replay(
                                            &translated,
                                            deepseek_replay,
                                        )
                                {
                                    retry_state.reasoning_replay_retried = true;
                                    history_repairs.reasoning_text = Some(
                                        history_repairs.reasoning_text.unwrap_or(false) || deepseek_replay,
                                    );
                                    retry_state.body = Some(repaired);
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_reasoning_text_replay_start",
                                            json!({
                                                "model":name,
                                                "order":route.order,
                                                "deployment_id":route.id,
                                                "route_key":route.info["route_key"].as_str(),
                                                "wire":reasoning_replay_key
                                                    .as_deref()
                                                    .and_then(|key| key.rsplit(':').next()),
                                                "status":status.as_u16(),
                                                "exception":reasoning_replay::trace_exception(
                                                    status.as_u16(),
                                                    &bytes
                                                )
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                                if client_has_audio && audio::unreadable(status.as_u16(), &bytes) {
                                    return audio::failure_response(
                                        &client_body,
                                        client_wire,
                                        streaming,
                                        audio::UNREADABLE_MESSAGE,
                                    );
                                }
                                if client_has_audio
                                    && audio::refusal(status.as_u16(), &bytes, &client_body)
                                {
                                    audio::remember(&app, route);
                                    audio_refused.lock().unwrap().insert(route.id.clone());
                                    if let Some(adapted) =
                                        audio::historical_without_audio(&client_body, &headers)
                                    {
                                        client_body = adapted;
                                        client_has_audio = audio::has_audio(&client_body);
                                        continue;
                                    }
                                    last = Some(audio::failure_response(
                                        &client_body,
                                        client_wire,
                                        streaming,
                                        audio::REFUSAL_MESSAGE,
                                    ));
                                    break;
                                }
                                if !forced_choice_retried
                                    && thinking::forced_choice_error(
                                        status.as_u16(),
                                        &bytes,
                                        &client_body,
                                    )
                                {
                                    let route_host = browser_compat::api_base_host(&route.base);
                                    let deepseek_retry =
                                        codex_contract::deepseek_tool_choice_retry_kwargs(
                                            status.as_u16(),
                                            &String::from_utf8_lossy(&bytes),
                                            &client_body,
                                            wire_surface(wire).unwrap_or(""),
                                            (!route_host.is_empty()).then_some(route_host.as_str()),
                                            None,
                                        );
                                    if let Some(updated) = deepseek_retry {
                                        client_body = updated;
                                        app.activity.record(
                                            "route-trace",
                                            codex_contract::route_trace(
                                                &client_body,
                                                "deepseek_forced_tool_choice_repaired",
                                                json!({"automatic": true}),
                                            ),
                                        );
                                    } else {
                                        client_body["tool_choice"] = json!("auto");
                                        codex_contract::forget_injected_choice(&mut client_body);
                                        for container in ["extra_body", "litellm_params"] {
                                            if let Some(values) = client_body
                                                .get_mut(container)
                                                .and_then(Value::as_object_mut)
                                            {
                                                values.remove("tool_choice");
                                                values.remove("function_call");
                                            }
                                        }
                                    }
                                    if let Some(object) = client_body.as_object_mut() {
                                        if !object
                                            .get("litellm_metadata")
                                            .is_some_and(Value::is_object)
                                        {
                                            object.insert("litellm_metadata".into(), json!({}));
                                        }
                                        if let Some(metadata) = object
                                            .get_mut("litellm_metadata")
                                            .and_then(Value::as_object_mut)
                                        {
                                            metadata.insert(
                                                "responses_forced_tool_choice_auto_retry".into(),
                                                json!(true),
                                            );
                                            metadata.insert(
                                                "_young_router_protocol_fallback_relax_tool_choice"
                                                    .into(),
                                                json!(true),
                                            );
                                        }
                                    }
                                    forced_choice_retried = true;
                                    continue;
                                }
                                if !retry_state.function_tool_schema_compat_retried
                                    && responses_tool_adapter
                                    && responses_bridge::is_function_tool_schema_compat_error(
                                        status.as_u16(),
                                        &bytes,
                                    )
                                    && let Some(repaired) =
                                        responses_bridge::function_tool_schema_compat_retry_body(
                                            &translated,
                                        )
                                {
                                    retry_state.function_tool_schema_compat_retried = true;
                                    retry_state.body = Some(repaired);
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_function_tool_schema_compat_retry_start",
                                            json!({
                                                "deployment_id": route.id,
                                                "deployment_order": route.order,
                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                "tool_types": responses_bridge::trace_tool_types(
                                                    &translated["tools"]
                                                ),
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                                if !retry_state.xhigh_reasoning_compat_retried
                                    && let Some(updated) =
                                        crate::responses_request::xhigh_reasoning_compat_retry_body(
                                            &translated,
                                            status.as_u16(),
                                            &String::from_utf8_lossy(&bytes),
                                        )
                                {
                                    let to_effort =
                                        crate::responses_request::xhigh_reasoning_compat_target_effort(
                                            &String::from_utf8_lossy(&bytes),
                                        );
                                    let original_exception = trace_details::exception(
                                        route,
                                        wire,
                                        status.as_u16(),
                                        &bytes,
                                    );
                                    retry_state.xhigh_reasoning_compat_retried = true;
                                    retry_state.xhigh_reasoning_compat_original_exception =
                                        Some(original_exception.clone());
                                    retry_state.body = Some(updated);
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "xhigh_reasoning_compat_retry_start",
                                            json!({
                                                "deployment_id": route.id,
                                                "deployment_order": route.order,
                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                "from_effort": "xhigh",
                                                "to_effort": to_effort,
                                                "exception": original_exception,
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                                if !replay_elided {
                                    let context_refusal = replay::refusal_body(&bytes)
                                        || serde_json::from_slice::<Value>(&bytes).is_ok_and(
                                            |value| {
                                                matches!(
                                            value["error"]["code"]
                                                .as_str()
                                                .or_else(|| value["error"]["type"].as_str()),
                                            Some(
                                                "context_length_exceeded"
                                                    | "context_window_exceeded"
                                                    | "max_context_length_exceeded"
                                            )
                                        )
                                            },
                                        );
                                    if context_refusal
                                        && let Some(rewritten) = replay::reasoning_elision_fallback(
                                            &client_body,
                                            replay::keep(&app.settings),
                                            replay::enabled(&app.settings),
                                            false,
                                            true,
                                        )
                                    {
                                        app.activity.record(
                                            "route-trace",
                                            codex_contract::route_trace(
                                                &client_body,
                                                "responses_reasoning_elision_fallback_start",
                                                json!({
                                                    "deployment_id": route.id,
                                                    "deployment_order": route.order,
                                                    "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                    "before_items": client_body["input"].as_array().map_or(0, Vec::len),
                                                    "after_items": rewritten["input"].as_array().map_or(0, Vec::len),
                                                    "kept_reasoning": replay::keep(&app.settings),
                                                    "exception": trace_details::exception(route, wire, status.as_u16(), &bytes),
                                                }),
                                            ),
                                        );
                                        client_body = rewritten;
                                        replay_elided = true;
                                        session_replay_shortened = true;
                                        continue;
                                    }
                                }
                                if context_window_known {
                                    let before_retry = client_body.clone();
                                    if context_window::retry_for_refusal_with_images(
                                        &app,
                                        &headers,
                                        &mut client_body,
                                        &String::from_utf8_lossy(&bytes),
                                        context_attempt,
                                    ) {
                                        let before_count =
                                            context_window::measure_tokens(&before_retry);
                                        let target = context_window::retry_target(
                                            &before_retry,
                                            &String::from_utf8_lossy(&bytes),
                                            context_attempt,
                                        )
                                        .unwrap_or(before_count);
                                        app.activity.record(
                                            "route-trace",
                                            context_window::trace_shrink_retry(
                                                &before_retry,
                                                &client_body,
                                                context_attempt,
                                                target,
                                                &String::from_utf8_lossy(&bytes),
                                            ),
                                        );
                                        context_attempt += 1;
                                        context_shrunk = true;
                                        input_token_floor =
                                            context_window::measured_input_tokens(&client_body);
                                        continue;
                                    }
                                }
                                if let Some(updated) =
                                    crate::responses_request::responses_context_truncation_fallback_body(
                                        &client_body,
                                        &String::from_utf8_lossy(&bytes),
                                        audio_compaction,
                                    )
                                {
                                    let attempts_before =
                                        crate::responses_request::responses_context_truncation_attempts(
                                            &client_body,
                                        );
                                    let attempt = attempts_before + 1;
                                    let original_exception = trace_details::exception(
                                        route,
                                        wire,
                                        status.as_u16(),
                                        &bytes,
                                    );
                                    responses_context_truncation_fallback_original_exception =
                                        Some(original_exception.clone());
                                    let mut updated = updated;
                                    context_window::retry_for_refusal(
                                        &mut updated,
                                        &String::from_utf8_lossy(&bytes),
                                        attempts_before,
                                    );
                                    client_body = updated;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_context_truncation_fallback_start",
                                            json!({
                                                "model": name,
                                                "deployment_id": route.id,
                                                "deployment_order": route.order,
                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                "attempt": attempt,
                                                "exception": original_exception,
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                            }
                            let missing_search = search && matches!(status.as_u16(), 404 | 501);
                            if missing_search {
                                // A missing search surface is independent of chat health.
                                let seconds = app.settings.search_unsupported_ttl();
                                if !seconds.is_zero() {
                                    *route.search_rejected_at.lock().unwrap() =
                                        Some(Instant::now());
                                }
                            }
                            let stream_health_pending = is_stream && native_gemini.is_none()
                                && up_headers.get("content-type")
                                    .and_then(|value| value.to_str().ok())
                                    .is_some_and(|value| value.contains("text/event-stream"));
                            if exact_chat_model && status.is_success() && !stream_health_pending {
                                return (StatusCode::BAD_GATEWAY, "Expected upstream event stream").into_response();
                            }
                            if status.is_success() && !native_operation {
                                if let Some(mode) = reasoning_compat_active_mode.take() {
                                    reasoning_compat_finished = true;
                                    if let Some(recorded) =
                                        reasoning_mapping::record_reasoning_parameters_compat(
                                            &app,
                                            route,
                                            mode,
                                            upstream_model,
                                        )
                                    {
                                        app.activity.record(
                                            "route-trace",
                                            codex_contract::route_trace(
                                                &client_body,
                                                "reasoning_parameters_compat_recorded",
                                                json!({
                                                    "deployment_id": route.id,
                                                    "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                    "cache_key": recorded.cache_key,
                                                    "mode": mode,
                                                    "ttl_seconds": recorded.ttl_seconds,
                                                    "expires_at": recorded.expires_at,
                                                }),
                                            ),
                                        );
                                    }
                                }
                                if context_shrunk {
                                    context_window::record_accepted_size(
                                        name,
                                        context_window::measured_input_tokens(&client_body)
                                            .unwrap_or(0),
                                    );
                                }
                                let mut h = route.state.lock().unwrap();
                                if search {
                                    *route.search_rejected_at.lock().unwrap() = None;
                                } else if !stream_health_pending {
                                    h.failed = 0;
                                    h.until = None;
                                    h.network_failure = false;
                                    h.cooldown_key = None;
                                    h.cooldown_scope = None;
                                }
                                if wire != first {
                                    h.learned = if wire == client_wire {
                                        None
                                    } else {
                                        Some((wire, Instant::now()))
                                    }
                                }
                                app.affinity.record(
                                    &app.settings,
                                    affinity_session.as_deref(),
                                    name,
                                    &route.id,
                                    route.info["route_key"].as_str().unwrap_or(&route.id),
                                    &[],
                                );
                                drop(h);
                                if !stream_health_pending {
                                    recovery::clear(
                                    &app.settings,
                                    &cfg.routes,
                                    route,
                                    Some(&recovery::CooldownTrace {
                                        activity: &app.activity,
                                        body: &client_body,
                                        exception: None,
                                    }),
                                    );
                                }
                                if wire != client_wire && !route.fixed {
                                    remember_protocol_fallback(
                                        &app.settings,
                                        route,
                                        client_wire,
                                        wire,
                                    );
                                }
                                if session_replay_shortened {
                                    replay::forget_too_large(
                                        &app.settings,
                                        affinity_session.as_deref(),
                                        name,
                                    );
                                }
                            } else if wire == first
                                && !route.fixed
                                && !media
                                && !direct
                                && !native_operation
                                && !route_image_only
                                && client_wire != route.wire
                                && matches!(status.as_u16(), 404 | 405 | 415 | 501)
                            {
                                app.affinity.clear(
                                    &app.settings,
                                    affinity_session.as_deref(),
                                    name,
                                    &route.id,
                                );
                                wire = if first == route.wire {
                                    client_wire
                                } else {
                                    route.wire
                                };
                                continue;
                            }
                            if matches!(status.as_u16(), 400 | 404 | 413 | 422)
                                && (thinking_candidate
                                    || visited.len() <= limit
                                    || (!vision_attempted
                                        && vision::candidate(&client_body, route, status)))
                                && !media
                                && !direct
                                && !native_operation
                                && !route_image_only
                            {
                                let context = if visited.len() <= limit {
                                    cfg.fallback_targets(name, "context_window_fallbacks")
                                } else {
                                    vec![]
                                };
                                let policy = if visited.len() <= limit {
                                    cfg.fallback_targets(name, "content_policy_fallbacks")
                                } else {
                                    vec![]
                                };
                                let vision_candidate = !vision_attempted
                                    && vision::candidate(&client_body, route, status);
                                if thinking_candidate
                                    || !context.is_empty()
                                    || !policy.is_empty()
                                    || vision_candidate
                                {
                                    let bytes = if let Some(bytes) = consumed_error_body.clone() {
                                        bytes
                                    } else {
                                        let Ok(bytes) = read_response_bytes(&mut up).await else {
                                            return StatusCode::BAD_GATEWAY.into_response();
                                        };
                                        bytes
                                    };
                                    if thinking_candidate
                                        && thinking_block_replay::is_thinking_required_error(
                                            status.as_u16(),
                                            &bytes,
                                        )
                                        && let Some(repaired) =
                                            thinking_block_replay::with_inserted_thinking_blocks(
                                                &translated,
                                            )
                                    {
                                        app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "thinking_block_replay_start",
                                            json!({
                                                "model":name,
                                                "order":route.order,
                                                "deployment_id":route.id,
                                                "route_key":route.info["route_key"].as_str(),
                                                "body":thinking_block_replay::body_thinking_summary(&repaired),
                                                "exception":trace_details::exception(route, wire, status.as_u16(), &bytes)
                                            }),
                                        ),
                                    );
                                        thinking_block_replay::capture_body(
                                            &repaired,
                                            &String::from_utf8_lossy(&bytes),
                                        );
                                        thinking_retry = Some(repaired);
                                        continue;
                                    }
                                    if vision_candidate
                                        && vision::applicable(&client_body, route, status, &bytes)
                                    {
                                        app.activity.record(
                                            "route-trace",
                                            codex_contract::route_trace(
                                                &client_body,
                                                "dsh_vision_router_fallback_start",
                                                json!({
                                                    "model": name,
                                                    "request": trace_details::request_summary_with_origin(&client_body, route, client_wire, wire, &app.settings, gemini_origin.as_ref()),
                                                    "exception": trace_details::exception(route, wire, status.as_u16(), &bytes),
                                                }),
                                            ),
                                        );
                                        if let Some(rewritten) = vision::rewrite(
                                            &app.client,
                                            &app.settings,
                                            &client_body,
                                            client_wire,
                                        )
                                        .await
                                        {
                                            client_body = rewritten;
                                            vision_attempted = true;
                                            app.activity.record(
                                                "route-trace",
                                                codex_contract::route_trace(
                                                    &client_body,
                                                    "dsh_vision_router_fallback_retry_start",
                                                    json!({
                                                        "model": name,
                                                        "request": trace_details::request_summary_with_origin(&client_body, route, client_wire, wire, &app.settings, gemini_origin.as_ref()),
                                                    }),
                                                ),
                                            );
                                            continue;
                                        }
                                        app.activity.record(
                                            "route-trace",
                                            codex_contract::route_trace(
                                                &client_body,
                                                "dsh_vision_router_fallback_error",
                                                json!({
                                                    "model": name,
                                                    "original_exception": trace_details::exception(route, wire, status.as_u16(), &bytes),
                                                    "exception": {"message": "dsh-vision-router produced no visual context"},
                                                }),
                                            ),
                                        );
                                    }
                                    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
                                    let code = parsed.as_ref().and_then(|v| {
                                        v["error"]["code"]
                                            .as_str()
                                            .or_else(|| v["error"]["type"].as_str())
                                    });
                                    let targets = match code {
                                        Some(
                                            "context_length_exceeded"
                                            | "context_window_exceeded"
                                            | "max_context_length_exceeded",
                                        ) => context,
                                        Some("content_filter" | "content_policy_violation") => {
                                            policy
                                        }
                                        _ => vec![],
                                    };
                                    if targets.is_empty() {
                                        consumed_error_body = Some(bytes);
                                    } else {
                                        let mut error = Response::new(Body::from(bytes));
                                        *error.status_mut() = status;
                                        for (k, v) in &up_headers {
                                            if !matches!(
                                                k.as_str(),
                                                "set-cookie"
                                                    | "transfer-encoding"
                                                    | "content-length"
                                                    | "connection"
                                                    | "keep-alive"
                                            ) {
                                                error.headers_mut().append(k, v.clone());
                                            }
                                        }
                                        if targets.iter().all(|t| visited.contains(t)) {
                                            return error;
                                        }
                                        groups.clear();
                                        groups.extend(targets);
                                        last = Some(error);
                                        continue 'groups;
                                    }
                                }
                            }
                            let mut client_gate = false;
                            if !status.is_success() && !image_bridge && !video {
                                app.affinity.clear(
                                    &app.settings,
                                    affinity_session.as_deref(),
                                    name,
                                    &route.id,
                                );
                            }
                            if !status.is_success() && !image_bridge {
                                let read = if let Some(bytes) = consumed_error_body.take() {
                                    Ok(bytes)
                                } else {
                                    read_response_bytes(&mut up).await
                                };
                                match read {
                                    Ok(bytes) => consumed_error_body = Some(bytes),
                                    Err(error) => {
                                        return if error.is_timeout() {
                                            (
                                                StatusCode::GATEWAY_TIMEOUT,
                                                "Upstream response timeout",
                                            )
                                                .into_response()
                                        } else {
                                            (
                                                StatusCode::BAD_GATEWAY,
                                                "Upstream response interrupted",
                                            )
                                                .into_response()
                                        };
                                    }
                                }
                            }
                            if !status.is_success()
                                && !image_bridge
                                && !browser_compatible_headers_retried
                                && consumed_error_body.as_deref().is_some_and(|bytes| {
                                    browser_compat::should_retry_with_browser_compatible_headers(
                                        &client_body,
                                        status.as_u16(),
                                        &String::from_utf8_lossy(bytes),
                                    )
                                })
                            {
                                browser_compatible_headers_retried = true;
                                let excluded_deployment_ids = client_body
                                    .get("_excluded_deployment_ids")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "browser_compatible_headers_retry_start",
                                        json!({
                                            "model": name,
                                            "deployment_id": route.id,
                                            "deployment_order": route.order,
                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "target_order": route.order,
                                            "excluded_deployment_ids": excluded_deployment_ids.clone(),
                                            "exception": trace_details::exception(
                                                route,
                                                wire,
                                                status.as_u16(),
                                                consumed_error_body.as_deref().unwrap_or_default()
                                            ),
                                        }),
                                    ),
                                );
                                continue;
                            }
                            if retrying_thinking
                                && !status.is_success()
                                && !image_bridge
                                && let Some(bytes) = consumed_error_body.as_deref()
                            {
                                app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &client_body,
                                    "thinking_block_replay_error",
                                    json!({
                                        "model":name,
                                        "order":route.order,
                                        "deployment_id":route.id,
                                        "route_key":route.info["route_key"].as_str(),
                                        "body":thinking_block_replay::body_thinking_summary(&translated),
                                        "body_shape":thinking_block_replay::body_shape_summary(&translated),
                                        "exception":trace_details::exception(route, wire, status.as_u16(), bytes)
                                    }),
                                ),
                            );
                            }
                            if wire == Wire::Responses
                                && !status.is_success()
                                && !media
                                && !direct
                                && !native_operation
                                && !route_image_only
                                && let Some(bytes) = consumed_error_body.as_deref()
                            {
                                if !history_repairs.strip_encrypted
                                    && reasoning_replay::is_encrypted_replay_refused(
                                        status.as_u16(),
                                        bytes,
                                    )
                                    && let Some(outcome) =
                                        reasoning_replay::with_encrypted_replay_stripped(
                                            &translated,
                                        )
                                {
                                    let dropped_items = outcome.dropped_items;
                                    let dropped_by_type = outcome.dropped_by_type;
                                    let repaired_items = outcome.repaired_items;
                                    retry_state.body = Some(outcome.body);
                                    history_repairs.strip_encrypted = true;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_encrypted_replay_stripped",
                                            json!({
                                                "dropped_items":dropped_items,
                                                "dropped_by_type":dropped_by_type,
                                                "repaired_items":repaired_items,
                                                "deployment_id":route.id,
                                                "route_key":route.info["route_key"].as_str(),
                                                "exception":reasoning_replay::trace_exception(
                                                    status.as_u16(),
                                                    bytes
                                                )
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                                if !history_repairs.bridge_agent_items
                                    && reasoning_replay::is_agent_message_item_refused(
                                        status.as_u16(),
                                        bytes,
                                    )
                                    && let Some(bridged) =
                                        reasoning_replay::with_agent_message_items_as_user_messages(
                                            &translated,
                                        )
                                {
                                    let converted = bridged.stats["converted"].clone();
                                    let dropped_empty = bridged.stats["dropped_empty"].clone();
                                    let dropped_encrypted_parts =
                                        bridged.stats["dropped_encrypted_parts"].clone();
                                    retry_state.body = Some(bridged.body);
                                    history_repairs.bridge_agent_items = true;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "agent_message_items_bridged",
                                            json!({
                                                "source":"refusal",
                                                "converted":converted,
                                                "dropped_empty":dropped_empty,
                                                "dropped_encrypted_parts":dropped_encrypted_parts,
                                                "deployment_id":route.id,
                                                "route_key":route.info["route_key"].as_str(),
                                                "exception":reasoning_replay::trace_exception(
                                                    status.as_u16(),
                                                    bytes
                                                )
                                            }),
                                        ),
                                    );
                                    continue;
                                }
                            }
                            if !retry_state.thinking_signature_error_logged
                                && retry_state.thinking_signature_retried
                                && !status.is_success()
                                && let Some(bytes) = consumed_error_body.as_deref()
                            {
                                retry_state.thinking_signature_error_logged = true;
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "thinking_signature_replay_error",
                                        json!({
                                            "model":name,
                                            "order":route.order,
                                            "deployment_id":route.id,
                                            "route_key":route.info["route_key"].as_str(),
                                            "exception":reasoning_replay::trace_exception(
                                                status.as_u16(),
                                                bytes
                                            )
                                        }),
                                    ),
                                );
                            }
                            if !retry_state.reasoning_replay_error_logged
                                && retry_state.reasoning_replay_retried
                                && !status.is_success()
                                && let Some(bytes) = consumed_error_body.as_deref()
                            {
                                retry_state.reasoning_replay_error_logged = true;
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "responses_reasoning_text_replay_error",
                                        json!({
                                            "model":name,
                                            "order":route.order,
                                            "deployment_id":route.id,
                                            "route_key":route.info["route_key"].as_str(),
                                            "exception":reasoning_replay::trace_exception(
                                                status.as_u16(),
                                                bytes
                                            )
                                        }),
                                    ),
                                );
                            }
                            let mut image_tool_capability_refusal = false;
                            if !status.is_success()
                                && capability_state::request_has_image_generation_tool(&client_body)
                                && consumed_error_body.as_deref().is_some_and(|bytes| {
                                    capability_state::is_image_generation_tool_capability_error(
                                        status.as_u16(),
                                        bytes,
                                    )
                                })
                            {
                                image_tool_capability_refusal = true;
                                if let Some(key) =
                                    capability_state::image_tool_unsupported_key(route)
                                {
                                    image_generation::remember_image_generation_tool_unsupported_metadata(
                                        &mut client_body,
                                        &key,
                                    );
                                }
                                let image_generation_attempts =
                                    image_generation::with_incremented_image_generation_tool_fallback_attempts(
                                        &mut client_body,
                                    );
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "image_generation_tool_runtime_fallback_next",
                                        json!({
                                            "model": name,
                                            "deployment_id": route.id,
                                            "deployment_order": route.order,
                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "request": trace_details::request_summary_with_origin(
                                                &client_body, route, client_wire, wire, &app.settings,
                                            gemini_origin.as_ref(),
                                            ),
                                            "exception": trace_details::exception(
                                                route,
                                                wire,
                                                status.as_u16(),
                                                consumed_error_body.as_deref().unwrap_or_default(),
                                            ),
                                            "attempts": image_generation_attempts
                                        }),
                                    ),
                                );
                                if let Some(state) =
                                    capability_state::remember_image_tool_unsupported(&app, route)
                                {
                                    let expires_at =
                                        state["expires_at"].as_f64().unwrap_or_default();
                                    let detected_at =
                                        state["detected_at"].as_f64().unwrap_or_default();
                                    app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "image_generation_tool_unsupported_recorded",
                                        json!({
                                            "model":name,
                                            "deployment_id":route.id,
                                            "route_key":route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "order":route.order,
                                            "ttl_seconds":expires_at - detected_at,
                                            "expires_at":expires_at,
                                            "exception":capability_state::trace_exception_summary(status.as_u16(),consumed_error_body.as_deref().unwrap_or_default(),route,wire)
                                        }),
                                    ),
                                );
                                }
                                if capability_state::image_generation_tool_all_deployments_unsupported(
                                    &app, &cfg, &name, &client_body,
                                ) {
                                    image_generation::mark_image_generation_all_deployments_unsupported(
                                        &mut client_body,
                                    );
                                    let unavailable_message =
                                        image_generation::image_generation_tool_unavailable_message(
                                            &app, &cfg,
                                        );
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "image_generation_tool_all_deployments_unsupported",
                                            json!({
                                                "request": trace_details::request_summary_with_origin(
                                                    &client_body, route, client_wire, wire, &app.settings,
                                                gemini_origin.as_ref(),
                                                ),
                                                "exception": trace_details::exception_with_reason(
                                                    route,
                                                    wire,
                                                    400,
                                                    unavailable_message.as_bytes(),
                                                    trace_details::IMAGE_GENERATION_TOOL_ALL_DEPLOYMENTS_UNSUPPORTED_REASON,
                                                ),
                                                "attempts": image_generation::request_image_generation_tool_fallback_attempts(&client_body)
                                            }),
                                        ),
                                    );
                                    return (
                                        StatusCode::BAD_REQUEST,
                                        Json(json!({"error":{
                                            "type":"invalid_request_error",
                                            "code":"image_generation_tool_unavailable",
                                            "message": unavailable_message
                                        }})),
                                    )
                                        .into_response();
                                }
                            }
                            let compaction_capability_refusal = !status.is_success()
                                && capability_state::needs_compaction_capability_probe(
                                    route,
                                    &client_body,
                                )
                                && consumed_error_body.as_deref().is_some_and(|bytes| {
                                    capability_state::compaction_failure_marks_unsupported(
                                        &app,
                                        route,
                                        status.as_u16(),
                                        &String::from_utf8_lossy(bytes),
                                    )
                                });
                            if client_wire == Wire::Responses
                                && operation == "responses"
                                && wire == Wire::Responses
                                && consumed_error_body.as_deref().is_some_and(|bytes| {
                                    responses_bridge::is_native_hosted_computer_unsupported(
                                        status.as_u16(),
                                        bytes,
                                        &client_body,
                                    )
                                })
                            {
                                return responses_bridge::hosted_computer_unavailable_response(
                                    &client_body,
                                );
                            }
                            if !status.is_success()
                                && let Some(bytes) = consumed_error_body.as_deref()
                                && let Some(cap) =
                                    output_token_cap::refusal_cap(&String::from_utf8_lossy(bytes))
                            {
                                // The refusal itself teaches this deployment's cap, even if
                                // a replay fails or the request has no adjustable budget.
                                output_token_cap::remember_cap(&app, route, cap);
                                app.activity.record(
                                    "route-trace",
                                    json!({
                                        "event":"output_token_cap_recorded",
                                        "model":name,
                                        "deployment_id":route.id,
                                        "cap":cap
                                    }),
                                );
                                if retry_output_cap.is_none()
                                    && output_token_cap::exceeds_cap(&translated, cap)
                                {
                                    retry_output_cap = Some(cap);
                                    app.activity.record(
                                        "route-trace",
                                        json!({
                                            "event":"output_token_cap_retry_start",
                                            "model":name,
                                            "deployment_id":route.id,
                                            "cap":cap
                                        }),
                                    );
                                    continue;
                                }
                            }
                            let chat_capable = route
                                .info
                                .get("upstream_url_surface")
                                .and_then(Value::as_str)
                                .is_some_and(|surface| {
                                    matches!(surface, "openai/chat" | "anthropic")
                                })
                                || route
                                    .info
                                    .get("supported_upstream_url_surfaces")
                                    .and_then(Value::as_array)
                                    .is_some_and(|surfaces| {
                                        surfaces.iter().any(|surface| {
                                            matches!(
                                                surface.as_str(),
                                                Some("openai/chat" | "anthropic")
                                            )
                                        })
                                    })
                                || route
                                    .info
                                    .get("upstream_protocol_mode")
                                    .and_then(Value::as_str)
                                    == Some("fallback");
                            if !responses_tool_adapter
                            && client_wire == Wire::Responses
                            && wire == Wire::Responses
                            && operation == "responses"
                            && let Some(bytes) = consumed_error_body.as_deref()
                            && (responses_bridge::is_native_client_tools_unsupported(
                                status.as_u16(),
                                bytes,
                                &client_body,
                            ) || forced_choice_retried
                                && responses_bridge::is_native_client_tools_unsupported_after_forced_choice(
                                    status.as_u16(),
                                    bytes,
                                    &client_body,
                                ))
                        {
                            responses_tool_adapter_forced = true;
                            continue;
                        }
                            if !web_search_bridge_retried
                                && client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && operation == "responses"
                                && capability_state::request_has_web_search(&client_body)
                                && let Some(bytes) = consumed_error_body.as_deref()
                                && responses_bridge::is_native_web_search_unsupported(
                                    status.as_u16(),
                                    bytes,
                                    true,
                                )
                            {
                                if let Some(state) =
                                    capability_state::remember_web_search_tool_unsupported(
                                        &app,
                                        route,
                                        &client_body,
                                        wire,
                                    )
                                {
                                    let expires_at =
                                        state["expires_at"].as_f64().unwrap_or_default();
                                    let detected_at =
                                        state["detected_at"].as_f64().unwrap_or_default();
                                    let cache_key = capability_state::web_search_cache_key_for(
                                        route,
                                        &client_body,
                                        wire,
                                    );
                                    app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "web_search_tool_unsupported_recorded",
                                        json!({
                                            "model":name,
                                            "deployment_id":route.id,
                                            "route_key":route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "order":route.order,
                                            "surface":state.get("surface").cloned().unwrap_or(Value::Null),
                                            "family":state.get("family").cloned().unwrap_or(Value::Null),
                                            "cache_key":cache_key,
                                            "ttl_seconds":expires_at - detected_at,
                                            "expires_at":expires_at,
                                            "exception":capability_state::trace_exception_summary(status.as_u16(),consumed_error_body.as_deref().unwrap_or_default(),route,wire)
                                        }),
                                    ),
                                );
                                }
                                if chat_capable {
                                    web_search_bridge_retried = true;
                                    wire = Wire::Chat;
                                    app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "responses_chat_bridge_native_web_search_fallback_start",
                                        json!({
                                            "deployment_id": route.id,
                                            "deployment_order": route.order,
                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null)
                                        }),
                                    ),
                                );
                                    continue;
                                }
                            }
                            if responses_chat_bridge_preemptive_logged
                                && !responses_chat_bridge_preemptive_retried
                                && client_wire == Wire::Responses
                                && wire == Wire::Chat
                                && operation == "responses"
                                && let Some(bytes) = consumed_error_body.as_deref()
                                && responses_bridge::is_responses_endpoint_not_found(
                                    status.as_u16(),
                                    bytes,
                                )
                            {
                                responses_chat_bridge_preemptive_retried = true;
                                let exception = trace_details::exception(
                                    route,
                                    wire,
                                    status.as_u16(),
                                    consumed_error_body.as_deref().unwrap_or_default(),
                                );
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "responses_chat_bridge_preemptive_retry_start",
                                        json!({
                                            "deployment_id": route.id,
                                            "deployment_order": route.order,
                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                            "status_code": status.as_u16(),
                                            "preemptive_reason": responses_chat_bridge_preemptive_reason,
                                            "exception": exception
                                        }),
                                    ),
                                );
                                continue;
                            }
                            if !responses_chat_bridge_retried
                                && client_wire == Wire::Responses
                                && wire == Wire::Responses
                                && operation == "responses"
                                && chat_capable
                                && let Some(bytes) = consumed_error_body.as_deref()
                                && let Some(reason) =
                                    responses_bridge::responses_chat_bridge_retry_reason(
                                        status.as_u16(),
                                        bytes,
                                    )
                            {
                                responses_chat_bridge_retried = true;
                                wire = Wire::Chat;
                                let event = if responses_tool_adapter {
                                    responses_tool_adapter_chat_retried = true;
                                    "responses_tool_adapter_chat_retry_start"
                                } else {
                                    "responses_chat_bridge_retry_start"
                                };
                                let retry_request = wire::translate(
                                    &route_body,
                                    client_wire,
                                    Wire::Chat,
                                    upstream_model,
                                );
                                app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &client_body,
                                    event,
                                    json!({
                                        "deployment_id": route.id,
                                        "deployment_order": route.order,
                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                        "reason": reason,
                                        "retry_tool_types": responses_bridge::trace_tool_types(&retry_request["tools"]),
                                        "retry_tool_names": responses_bridge::trace_tool_names(&retry_request["tools"]),
                                        "retry_has_web_search_options": retry_request.get("web_search_options").is_some()
                                    }),
                                ),
                            );
                                continue;
                            }
                            if video
                                && !image_bridge
                                && status == StatusCode::BAD_REQUEST
                                && !json_attempt
                                && !video_json_retried
                                && let (Some(request), Some(bytes)) =
                                    (video_request.as_ref(), consumed_error_body.as_ref())
                                && request.can_retry()
                                && video_json::format_refusal(status.as_u16(), bytes)
                            {
                                app.activity.record(
                                    "route-trace",
                                    json!({
                                        "event":"video_json_serialization_retry",
                                        "model":upstream_model,
                                        "status_code":400,
                                        "reason":"upstream_requires_json"
                                    }),
                                );
                                video_json_retried = true;
                                video_json_json_attempt = Some(true);
                                continue;
                            }
                            if !status.is_success() && !image_bridge {
                                if video {
                                    app.affinity.clear(
                                        &app.settings,
                                        affinity_session.as_deref(),
                                        name,
                                        &route.id,
                                    );
                                }
                                if let Some(bytes) = consumed_error_body.as_ref() {
                                    client_gate = fingerprint::demands(bytes);
                                    if client_gate {
                                        fingerprint::remember(
                                            route,
                                            app.settings.timeout(
                                                "YOUNG_ROUTER_CLIENT_FINGERPRINT_TTL_SECONDS",
                                            ),
                                            &app.activity,
                                            &client_body,
                                        );
                                    }
                                }
                            }
                            let mut retry = client_gate
                                || image_bridge && !status.is_success()
                                || responses_chat_bridge_retried && !status.is_success()
                                || image_tool_capability_refusal
                                || compaction_capability_refusal
                                || missing_search
                                || status.is_server_error()
                                || matches!(status.as_u16(), 408 | 429)
                                || native_operation && matches!(status.as_u16(), 404 | 405)
                                || streaming
                                    && !(route_recovery_poll_attempt_body(&client_body)
                                        && reasoning_replay::is_contract_error(
                                            status.as_u16(),
                                            consumed_error_body.as_deref().unwrap_or_default(),
                                        ))
                                    && streaming_error_fallback::is_eligible_response(
                                        status.as_u16(),
                                        consumed_error_body.as_deref().unwrap_or_default(),
                                        &client_body,
                                    )
                                || !image_bridge
                                    && consumed_error_body.as_deref().is_some_and(|bytes| {
                                        streaming_error_fallback::priority_deployment_failover_error(
                                            status.as_u16(),
                                            bytes,
                                            &client_body,
                                        )
                                    });
                            if workbuddy_paid_retry_active {
                                retry = false;
                            }
                            if retry
                                && !client_gate
                                && !native_operation
                                && !search
                                && !image_bridge
                            {
                                let error_text = consumed_error_body
                                    .as_deref()
                                    .map(|bytes| {
                                        String::from_utf8_lossy(bytes).to_ascii_lowercase()
                                    })
                                    .unwrap_or_default();
                                let reason = consumed_error_body.as_deref().map(|bytes| {
                                    trace_details::trace_reason(status.as_u16(), bytes)
                                });
                                let recovery_only = matches!(
                                    reason.as_deref(),
                                    Some(
                                        "model-concurrency-limit"
                                            | "upstream-channel-refused"
                                            | "upstream-queued"
                                            | "no-available-deployment"
                                            | "upstream-client-identity-required"
                                            | "upstream-tool-history-rejected"
                                            | "upstream-input-modality-unsupported"
                                            | "upstream-request-field-rejected"
                                    )
                                );
                                let error_policy = matches!(
                                    reason.as_deref(),
                                    Some(
                                        "terminal-prompt-or-policy"
                                            | "context-size-refused"
                                            | "upstream-request-body-too-large"
                                            | "upstream-request-body-capacity"
                                            | "responses-schema-unsupported"
                                            | "upstream-gateway-bad-request"
                                            | "image-parameter-or-capability-bad-request"
                                            | "upstream-compatible-bad-request"
                                            | "upstream-max-tokens-cap"
                                            | "invalid-audio-data"
                                            | "audio-input-unsupported"
                                            | "image-generation-tool-all-deployments-unsupported"
                                            | "thinking-tool-choice-refused"
                                            | "reasoning-effort-unsupported"
                                            | "local-gateway-auth-rejected"
                                            | "encrypted-replay-refused"
                                    )
                                ) || trace_classifier::ssl_verification_error(
                                    &error_text,
                                );
                                let class = if recovery_only {
                                    None
                                } else if status.as_u16() == 402
                                    || trace_classifier::balance_error(&error_text)
                                {
                                    Some(recovery::Failure::Balance)
                                } else if matches!(
                                    reason.as_deref(),
                                    Some("upstream-relay-capacity" | "upstream-model-unavailable")
                                ) {
                                    Some(recovery::Failure::Server)
                                } else if status.as_u16() == 403 {
                                    Some(recovery::Failure::RequestError)
                                } else if error_policy {
                                    None
                                } else if reason.as_deref() == Some("upstream-network-connectivity")
                                {
                                    None
                                } else if status.as_u16() == 429
                                    || reason.as_deref() == Some("upstream-temporary-text")
                                {
                                    Some(recovery::Failure::RateLimit {
                                        closed_window: recovery::is_quota_window_rate_limit(
                                            status.as_u16(),
                                            &error_text,
                                            recovery::quota_reset_horizon_seconds(&app.settings),
                                            recovery::retry_after_header(&up_headers),
                                        ),
                                    })
                                } else if status.as_u16() == 408
                                    || status.is_server_error()
                                    || matches!(
                                        reason.as_deref(),
                                        Some(
                                            "upstream-model-not-found" | "upstream-auth-or-balance"
                                        )
                                    )
                                    || reason
                                        .as_deref()
                                        .is_some_and(|value| value.starts_with("upstream-status-"))
                                {
                                    Some(recovery::Failure::Server)
                                } else if matches!(
                                    reason.as_deref(),
                                    Some(
                                        "upstream-session-rejected"
                                            | "upstream-account-restricted"
                                            | "upstream-client-version-rejected"
                                            | "upstream-model-unpriced"
                                    )
                                ) {
                                    Some(recovery::Failure::RequestError)
                                } else {
                                    None
                                };
                                balance_refused = matches!(class, Some(recovery::Failure::Balance));
                                if let Some(class) = class
                                    && recovery::record(
                                        &app.settings,
                                        route,
                                        class,
                                        compact,
                                        cfg.group_deployment_count(&route.name),
                                        Some(&recovery::CooldownTrace {
                                            activity: &app.activity,
                                            body: &client_body,
                                            exception: Some(trace_details::exception_for(
                                                route,
                                                wire,
                                                status.as_u16(),
                                                consumed_error_body.as_deref().unwrap_or_default(),
                                                &app.settings,
                                                recovery::retry_after_header(&up_headers),
                                            )),
                                        }),
                                    )
                                    .is_error()
                                {
                                    retry = false;
                                }
                            }
                            if retry
                                && same_retries_left > 0
                                && !client_gate
                                && !image_bridge
                                && !native_operation
                                && !search
                            {
                                same_retries_left -= 1;
                                continue;
                            }
                            if retry && !status.is_success() && !image_bridge {
                                let exception = trace_details::exception_for(
                                    route,
                                    wire,
                                    status.as_u16(),
                                    consumed_error_body.as_deref().unwrap_or_default(),
                                    &app.settings,
                                    recovery::retry_after_header(&up_headers),
                                );
                                app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &client_body,
                                    "deployment_failover_marked",
                                    json!({
                                        "deployment_id": route.id,
                                        "deployment_order": route.order,
                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                        "request": image_inputs::attach_image_budget(
                                            trace_details::request_summary_with_origin(
                                                &client_body,
                                                route,
                                                client_wire,
                                                wire,
                                                &app.settings,
                                            gemini_origin.as_ref(),
                                            ),
                                            &client_body,
                                        ),
                                        "exception": exception,
                                    }),
                                ),
                            );
                            }
                            if !status.is_success()
                                && !image_bridge
                                && client_wire == Wire::Responses
                                && operation == "responses"
                            {
                                let event = if responses_chat_bridge_preemptive_retried {
                                    Some("responses_chat_bridge_preemptive_retry_error")
                                } else if responses_tool_adapter_chat_retried {
                                    Some("responses_tool_adapter_chat_retry_error")
                                } else if responses_tool_adapter {
                                    Some("responses_tool_adapter_error")
                                } else if web_search_bridge_retried {
                                    Some("responses_chat_bridge_native_web_search_fallback_error")
                                } else if responses_chat_bridge_retried {
                                    Some("responses_chat_bridge_retry_error")
                                } else if responses_chat_bridge_preemptive_logged {
                                    Some("responses_chat_bridge_preemptive_error")
                                } else {
                                    None
                                };
                                if let Some(event) = event {
                                    let exception = trace_details::exception(
                                        route,
                                        wire,
                                        status.as_u16(),
                                        consumed_error_body.as_deref().unwrap_or_default(),
                                    );
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            event,
                                            json!({
                                                "deployment_id": route.id,
                                                "deployment_order": route.order,
                                                "status_code": status.as_u16(),
                                                "preemptive_reason": responses_chat_bridge_preemptive_reason,
                                                "exception": exception
                                            }),
                                        ),
                                    );
                                }
                                if retry_state.function_tool_schema_compat_retried
                                    && !retry_state.function_tool_schema_compat_retry_error_logged
                                {
                                    retry_state.function_tool_schema_compat_retry_error_logged = true;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_function_tool_schema_compat_retry_error",
                                            json!({
                                                "deployment_id": route.id,
                                                "deployment_order": route.order,
                                                "status_code": status.as_u16(),
                                                "exception": trace_details::exception(
                                                    route,
                                                    wire,
                                                    status.as_u16(),
                                                    consumed_error_body
                                                        .as_deref()
                                                        .unwrap_or_default(),
                                                ),
                                            }),
                                        ),
                                    );
                                }
                                if retry_state.xhigh_reasoning_compat_retried
                                    && !retry_state.xhigh_reasoning_compat_retry_error_logged
                                {
                                    retry_state.xhigh_reasoning_compat_retry_error_logged = true;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "xhigh_reasoning_compat_retry_error",
                                            json!({
                                                "deployment_id": route.id,
                                                "deployment_order": route.order,
                                                "status_code": status.as_u16(),
                                                "original_exception": retry_state.xhigh_reasoning_compat_original_exception.clone().unwrap_or(Value::Null),
                                                "exception": trace_details::exception(
                                                    route,
                                                    wire,
                                                    status.as_u16(),
                                                    consumed_error_body
                                                        .as_deref()
                                                        .unwrap_or_default(),
                                                ),
                                            }),
                                        ),
                                    );
                                }
                                if crate::responses_request::responses_context_truncation_attempts(
                                    &client_body,
                                ) > 0
                                    && !responses_context_truncation_fallback_error_logged
                                {
                                    responses_context_truncation_fallback_error_logged = true;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &client_body,
                                            "responses_context_truncation_fallback_error",
                                            json!({
                                                "deployment_id": route.id,
                                                "deployment_order": route.order,
                                                "status_code": status.as_u16(),
                                                "original_exception": responses_context_truncation_fallback_original_exception.clone().unwrap_or(Value::Null),
                                                "exception": trace_details::exception(
                                                    route,
                                                    wire,
                                                    status.as_u16(),
                                                    consumed_error_body
                                                        .as_deref()
                                                        .unwrap_or_default(),
                                                ),
                                            }),
                                        ),
                                    );
                                }
                            }
                            if !status.is_success()
                                && client_wire == Wire::Responses
                                && (history_repairs.reasoning_text.is_some() || history_repairs.strip_encrypted)
                                && !route_recovery_poll_attempt_body(&client_body)
                                && let Some(bytes) = consumed_error_body.as_deref()
                            {
                                let terminal = if history_repairs.reasoning_text.is_some()
                                    && reasoning_replay::is_contract_error(status.as_u16(), bytes)
                                {
                                    Some((
                                        "invalid_request_error",
                                        "invalid_prompt",
                                        reasoning_replay::upstream_thinking_replay_rejected_message(
                                            &name,
                                        ),
                                    ))
                                } else if history_repairs.strip_encrypted
                                    && reasoning_replay::is_encrypted_replay_refused(
                                        status.as_u16(),
                                        bytes,
                                    )
                                {
                                    Some((
                                        "server_error",
                                        "encrypted_replay_unreadable",
                                        reasoning_replay::upstream_encrypted_replay_refused_message(
                                            &name,
                                        ),
                                    ))
                                } else {
                                    None
                                };
                                if let Some((error_type, code, message)) = terminal {
                                    if !candidates.is_empty() || !groups.is_empty() {
                                        let mut failed = Response::new(Body::from(
                                            consumed_error_body.clone().unwrap_or_default(),
                                        ));
                                        *failed.status_mut() = status;
                                        for (k, v) in &up_headers {
                                            if !matches!(
                                                k.as_str(),
                                                "set-cookie"
                                                    | "transfer-encoding"
                                                    | "content-length"
                                                    | "connection"
                                                    | "keep-alive"
                                            ) {
                                                failed.headers_mut().append(k.clone(), v.clone());
                                            }
                                        }
                                        last = Some(failed);
                                        break 'candidate;
                                    }
                                    if streaming {
                                        let event = responses_terminal::failed_event(
                                            &name, error_type, code, message,
                                        );
                                        let body =
                                            format!("event: response.failed\ndata: {event}\n\n");
                                        return (
                                            StatusCode::OK,
                                            [("content-type", "text/event-stream")],
                                            body,
                                        )
                                            .into_response();
                                    }
                                    return (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({"error":{"type":error_type,"code":code,"message":message}})),
                                )
                                    .into_response();
                                }
                            }
                            if !status.is_success()
                                && client_wire == Wire::Responses
                                && history_repairs.bridge_agent_items
                                && consumed_error_body.as_deref().is_some_and(|bytes| {
                                    reasoning_replay::is_agent_message_item_refused(
                                        status.as_u16(),
                                        bytes,
                                    )
                                })
                                && (!candidates.is_empty() || !groups.is_empty())
                            {
                                last = Some(
                                    Response::builder()
                                        .status(status)
                                        .body(Body::from(
                                            consumed_error_body.clone().unwrap_or_default(),
                                        ))
                                        .unwrap(),
                                );
                                break 'candidate;
                            }
                            let mut response = Response::builder().status(status);
                            for (k, v) in &up_headers {
                                if matches!(
                                    k.as_str(),
                                    "set-cookie"
                                        | "transfer-encoding"
                                        | "content-length"
                                        | "connection"
                                        | "keep-alive"
                                ) || (fake_stream_active
                                    && k.as_str().eq_ignore_ascii_case("content-type"))
                                {
                                    continue;
                                }
                                response = response.header(k, v)
                            }
                            if fake_stream_active && status.is_success() {
                                response = response.header("content-type", "text/event-stream");
                            }
                            if status.is_success()
                                && restored_reasoning::applies(
                                    &client_body,
                                    &headers,
                                    client_wire,
                                    is_stream,
                                )
                            {
                                response = response.header("x-reasoning-included", "true");
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &client_body,
                                        "responses_reasoning_included_header",
                                        json!({
                                            "applied": true,
                                            "response_type": "stream",
                                        }),
                                    ),
                                );
                            }
                            let content_type = up_headers
                                .get("content-type")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            if retry && (!candidates.is_empty() || !groups.is_empty()
                                || balance_refused && !deferred_peers.is_empty()) {
                                request_attempt.http_failure(
                                    status.as_u16(),
                                    consumed_error_body.as_deref().unwrap_or_default(),
                                );
                                let body = consumed_error_body
                                    .map(Body::from)
                                    .unwrap_or_else(Body::empty);
                                last = Some(response.body(body).unwrap());
                                break;
                            }
                            let body = if status.is_success() && is_stream {
                                if content_type.contains("text/event-stream") {
                                    let bridge = (wire != client_wire || legacy).then(|| {
                                        crate::wire_response::Bridge::new(
                                            wire,
                                            client_wire,
                                            route.name.clone(),
                                        )
                                        .stream_usage(
                                            client_body["stream_options"]["include_usage"]
                                                .as_bool(),
                                        )
                                        .legacy(legacy)
                                        .claude_auto_mode(claude_server_review)
                                        .tools(
                                            if client_wire == Wire::Responses {
                                                &client_body["tools"]
                                            } else {
                                                &Value::Null
                                            },
                                        )
                                    });
                                    let request_log = request_attempt.clone();
                                    let required_call_choice = (client_wire == Wire::Responses)
                                        .then(|| {
                                            codex_contract::required_tool_call_choice(&client_body)
                                        })
                                        .flatten()
                                        .and_then(|choice| {
                                            if wire_tool_choice.is_none() {
                                                app.activity.record(
                                                    "route-trace",
                                                    codex_contract::route_trace(
                                                        &client_body,
                                                        "codex_required_call_unenforced",
                                                        json!({"choice": choice, "reason": "tool_choice_not_on_wire", "deployment_id": route.id}),
                                                    ),
                                                );
                                            }
                                            wire_tool_choice
                                        });
                                    let trailing_progress = (client_wire == Wire::Responses)
                                        .then(|| {
                                            codex_contract::required_tool_call_trailing_progress(
                                                &client_body,
                                            )
                                        })
                                        .unwrap_or(0);
                                    let progress_loop_checkpoint = client_wire == Wire::Responses
                                        && codex_contract::progress_loop_checkpoint_present(
                                            &client_body,
                                        );
                                    let lifecycle_choices = required_call_choice.as_deref()
                                        .map(|choice| {
                                            codex_contract::textual_lifecycle_recovery_choices(
                                                &client_body,
                                                choice,
                                            )
                                        })
                                        .unwrap_or_default();
                                    let tool_search_recovery = client_wire == Wire::Responses
                                        && required_call_choice.as_deref() == Some("required")
                                        && codex_contract::declares_tool_search(&client_body);
                                    let replayed_reasoning = if wire == Wire::Responses
                                        && client_wire == Wire::Responses
                                    {
                                        crate::affinity::reasoning_ids(
                                            route_body["input"].as_array(),
                                        )
                                    } else {
                                        Vec::new()
                                    };
                                    let input_token_upper_bound = (client_wire == Wire::Responses)
                                        .then(|| {
                                            context_window::input_token_upper_bound(
                                                &headers,
                                                &client_body,
                                            )
                                        })
                                        .flatten();
                                    let output_budget = (client_wire == Wire::Responses)
                                        .then(|| {
                                            responses_terminal::output_token_budget(&client_body)
                                        })
                                        .flatten();
                                    let handoff_trailing = (client_wire == Wire::Responses)
                                        .then(|| {
                                            codex_handoff::handoff_summary_tail_count(&client_body)
                                        })
                                        .unwrap_or(0);
                                    let handoff_goal_context = client_wire == Wire::Responses
                                        && codex_handoff::latest_user_is_goal_context(&client_body);
                                    let trace_context =
                                        codex_contract::route_trace_context(&client_body);
                                    let trace_request = image_inputs::attach_image_budget(
                                        trace_details::request_summary_with_origin(
                                            &client_body,
                                            route,
                                            client_wire,
                                            wire,
                                            &app.settings,
                                        gemini_origin.as_ref(),
                                        ),
                                        &client_body,
                                    );
                                    let generation = generation_request
                                        .as_ref()
                                        .and_then(|request| {
                                            let protocol = generation_protocol?;
                                            let followup = generation_followup
                                                .get()
                                                .and_then(std::sync::Weak::upgrade)?;
                                            Some(generation_runtime::StreamAdapter {
                                                protocol,
                                                routes: generation_routes.clone(),
                                                request: request.clone(),
                                                followup,
                                            })
                                        });
                                    stream::Delivery {
                                        app: app.clone(),
                                        request_log: Some(request_log),
                                        announced_response: if client_wire == Wire::Responses {
                                            announced_response_slot.clone()
                                        } else {
                                            None
                                        },
                                        model: route.name.clone(),
                                        compact,
                                        order: route.retry_order.unwrap_or(route.order),
                                        wire,
                                        client_wire,
                                        bridge,
                                        permit: permit_guard.take().unwrap(),
                                        timers,
                                        require_answer: client_wire == Wire::Responses,
                                        allow_reasoning: client_wire == Wire::Responses
                                            && replay::allows_public_reasoning(&client_body),
                                        codex: codex_request,
                                        codex_desktop,
                                        required_call_choice,
                                        trailing_progress,
                                        progress_loop_checkpoint,
                                        lifecycle_choices,
                                        tool_search_recovery,
                                        handoff_trailing,
                                        handoff_goal_context,
                                        trace_context,
                                        trace_request,
                                        route_key: route
                                            .info
                                            .get("route_key")
                                            .cloned()
                                            .unwrap_or(Value::Null),
                                        fast_tier_service_tier:
                                            codex_fast_tier::injected_request_service_tier(
                                                &client_body,
                                            ),
                                        web_search_request: client_body.clone(),
                                        messages_search_blocks: messages_search_blocks.clone(),
                                        claude_server_review,
                                        affinity_session: affinity_session.clone(),
                                        route_id: route.id.clone(),
                                        replayed_reasoning,
                                        tool_history,
                                        input_token_floor,
                                        input_token_upper_bound,
                                        output_budget,
                                        antigravity: antigravity_validation,
                                        empty_chat_stop: client_wire == Wire::Chat
                                            && antigravity::request_allows_empty_chat_stop(
                                                &client_body,
                                            ),
                                        streaming_retry: streaming_retry_slot.get(),
                                        system_prompt: system_prompt_state
                                            .clone()
                                            .map(|state| (state, translated.clone())),
                                        system_prompt_retry: system_prompt_retry_slot.get(),
                                        audio: client_has_audio.then(|| {
                                            audio::StreamState::new(
                                                route.id.clone(),
                                                audio_group_routes.clone(),
                                                audio_refused.clone(),
                                                audio_compaction,
                                            )
                                        }),
                                        gemini_sse: dispatch_generation_is_gemini
                                            && native_gemini.is_none(),
                                        native_gemini: native_gemini.is_some(),
                                        generation,
                                        workbuddy_chat: buddy_chat_send,
                                        workbuddy_paid_notice: workbuddy_paid_notice.clone(),
                                    }
                                    .body(up, prefix)
                                } else if fake_stream_active {
                                    let held_permit = permit_guard.take().unwrap();
                                    match up.bytes().await {
                                        Ok(bytes) => {
                                            let sse = serde_json::from_slice::<Value>(&bytes)
                                                .ok()
                                                .and_then(|value| {
                                                    reasoning_capability::fake_stream_sse(&value)
                                                });
                                            let _keep = &held_permit;
                                            match sse {
                                                Some(body) => Body::from(body),
                                                None => Body::from(bytes),
                                            }
                                        }
                                        Err(error) => {
                                            let (code, message) = if error.is_timeout() {
                                                (
                                                    StatusCode::GATEWAY_TIMEOUT,
                                                    "Upstream response timeout",
                                                )
                                            } else {
                                                (
                                                    StatusCode::BAD_GATEWAY,
                                                    "Upstream response interrupted",
                                                )
                                            };
                                            return (code, message).into_response();
                                        }
                                    }
                                } else {
                                    let held_permit = permit_guard.take().unwrap();
                                    Body::from_stream(up.bytes_stream().map(move |result| {
                                        let _keep = &held_permit;
                                        result.map_err(std::io::Error::other)
                                    }))
                                }
                            } else {
                                let mut bytes = match (consumed_error_body, checked_json) {
                                    (Some(bytes), _) => Ok(bytes),
                                    (_, Some(bytes)) => bytes,
                                    _ => up.bytes().await,
                                };
                                if status.is_success()
                                    && !streaming
                                    && let Some(state) = system_prompt_state.as_ref()
                                    && let Ok(original) = &bytes
                                    && let Ok(value) = serde_json::from_slice::<Value>(original)
                                {
                                    let visible =
                                        system_prompt_guard::response_visible_text(&value);
                                    if !visible.trim().is_empty() {
                                        if system_prompt_guard::marker_status(
                                            &visible,
                                            &state.marker,
                                        ) == system_prompt_guard::MarkerStatus::Present
                                        {
                                            app.activity.record(
                                                "route-trace",
                                                codex_contract::route_trace(
                                                    &client_body,
                                                    "system_prompt_marker_present",
                                                    json!({
                                                        "deployment_id": route.id,
                                                        "injected": state.injected,
                                                        "stream": false,
                                                    }),
                                                ),
                                            );
                                            let (stripped, changed) =
                                                system_prompt_guard::strip_marker_from_response(
                                                    &value,
                                                    &state.marker,
                                                );
                                            if changed {
                                                bytes = Ok(serde_json::to_vec(&stripped)
                                                    .expect("JSON value always serializes")
                                                    .into());
                                            }
                                        } else {
                                            let allow_retry = !state.injected;
                                            let retry = system_prompt_retry_slot.get();
                                            app.activity.record(
                                                "route-trace",
                                                codex_contract::route_trace(
                                                    &client_body,
                                                    "system_prompt_marker_missing",
                                                    json!({
                                                        "deployment_id": route.id,
                                                        "injected": state.injected,
                                                        "retrying": allow_retry && retry.is_some(),
                                                        "stream": false,
                                                    }),
                                                ),
                                            );
                                            if allow_retry
                                                && let Some(retry) = retry
                                                && let Some(payload) =
                                                    system_prompt_guard::build_retry_payload(
                                                        &translated,
                                                        state,
                                                        &route.id,
                                                        false,
                                                    )
                                            {
                                                app.activity.record(
                                                    "route-trace",
                                                    codex_contract::route_trace(
                                                        &client_body,
                                                        "system_prompt_retry_start",
                                                        json!({
                                                            "method": "acompletion",
                                                            "target_deployment_id": route.id,
                                                            "stream": false,
                                                        }),
                                                    ),
                                                );
                                                drop(permit_guard.take());
                                                let (response, _) =
                                                    retry(&route.id, Some(payload)).await;
                                                return response;
                                            }
                                        }
                                    }
                                }
                                match bytes {
                                    Ok(b) if video && status.is_success() => {
                                        let Ok(mut data) = serde_json::from_slice::<Value>(&b)
                                        else {
                                            return StatusCode::BAD_GATEWAY.into_response();
                                        };
                                        if app.videos.register(route, &mut data).is_err() {
                                            return StatusCode::BAD_GATEWAY.into_response();
                                        }
                                        Body::from(data.to_string())
                                    }
                                    Ok(b)
                                        if status.is_success()
                                            && (wire != client_wire || legacy)
                                            && content_type.contains("application/json") =>
                                    {
                                        match serde_json::from_slice::<Value>(&b) {
                                            Ok(mut value) => {
                                                if client_wire == Wire::Responses
                                                    && wire == Wire::Responses
                                                {
                                                    record_reasoning_feedback(
                                                        &app,
                                                        affinity_session.as_deref(),
                                                        name,
                                                        &route.id,
                                                        &route.info["route_key"],
                                                        &crate::affinity::reasoning_ids(
                                                            route_body["input"].as_array(),
                                                        ),
                                                        &value,
                                                        &thinking_trace_context,
                                                    );
                                                }
                                                if wire == Wire::Chat
                                                    && let Some(notice) = workbuddy_paid_notice.as_deref()
                                                {
                                                    workbuddy::prepend_chat_notice(&mut value, notice);
                                                }
                                                let mut answer =
                                                    crate::wire_response::json_response(
                                                        &value,
                                                        wire,
                                                        client_wire,
                                                        &route.name,
                                                    );
                                                if client_wire == Wire::Responses
                                                    && wire != client_wire
                                                {
                                                    wire::ToolMap::new(&client_body["tools"])
                                                        .restore_response(&mut answer);
                                                    generation_restore::Restoration::from_request(&client_body)
                                                        .restore_response(&mut answer);
                                                }
                                                if client_wire == Wire::Responses
                                                && wire == Wire::Chat
                                                && !legacy
                                                && !capability_state::request_has_image_generation_tool(
                                                    &client_body,
                                                )
                                                && responses_bridge::response_is_effectively_empty(
                                                    &answer,
                                                )
                                            {
                                                let response_types =
                                                    responses_bridge::response_types(&answer);
                                                if responses_chat_bridge_empty_retried {
                                                    app.activity.record(
                                                        "route-trace",
                                                        codex_contract::route_trace(
                                                            &client_body,
                                                            "responses_chat_bridge_empty_response",
                                                            json!({
                                                                "model": name,
                                                                "deployment_id": route.id,
                                                                "deployment_order": route.order,
                                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                                "response_types": response_types
                                                            }),
                                                        ),
                                                    );
                                                    let message = format!(
                                                        "Responses chat bridge returned an empty assistant response for {} after retry; treating it as an upstream failure instead of completing the Codex turn.",
                                                        route.name
                                                    );
                                                    let exception = trace_details::exception(
                                                        route,
                                                        wire,
                                                        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                                                        message.as_bytes(),
                                                    );
                                                    let _ = recovery::record(
                                                        &app.settings,
                                                        route,
                                                        recovery::Failure::Server,
                                                        compact,
                                                        cfg.group_deployment_count(&route.name),
                                                        Some(&recovery::CooldownTrace {
                                                            activity: &app.activity,
                                                            body: &client_body,
                                                            exception: Some(exception.clone()),
                                                        }),
                                                    );
                                                    app.activity.record(
                                                        "route-trace",
                                                        codex_contract::route_trace(
                                                            &client_body,
                                                            "deployment_failover_marked",
                                                            json!({
                                                                "deployment_id": route.id,
                                                                "deployment_order": route.order,
                                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                                "exception": exception
                                                            }),
                                                        ),
                                                    );
                                                    last = Some(
                                                        (
                                                            StatusCode::SERVICE_UNAVAILABLE,
                                                            Json(json!({
                                                                "error":{
                                                                    "type":"api_error",
                                                                    "code":"upstream_empty_response",
                                                                    "message":message
                                                                }
                                                            })),
                                                        )
                                                            .into_response(),
                                                    );
                                                    break 'candidate;
                                                }
                                                responses_chat_bridge_empty_retried = true;
                                                responses_chat_bridge_empty_retry_pending = true;
                                                app.activity.record(
                                                    "route-trace",
                                                    codex_contract::route_trace(
                                                        &client_body,
                                                        "responses_chat_bridge_empty_retry_start",
                                                        json!({
                                                            "model": name,
                                                            "deployment_id": route.id,
                                                            "deployment_order": route.order,
                                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null)
                                                        }),
                                                    ),
                                                );
                                                continue;
                                            }
                                                if responses_chat_bridge_empty_retried {
                                                    app.activity.record(
                                                    "route-trace",
                                                    codex_contract::route_trace(
                                                        &client_body,
                                                        "responses_chat_bridge_empty_retry_success",
                                                        json!({
                                                            "model": name,
                                                            "deployment_id": route.id,
                                                            "deployment_order": route.order,
                                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                            "response_types": responses_bridge::response_types(&answer)
                                                        }),
                                                    ),
                                                );
                                                }
                                                if legacy {
                                                    crate::wire_response::legacy_answer(&mut answer)
                                                }
                                                image_inputs::sanitize_response_echoed_request_images(
                                                    &mut answer,
                                                    &client_body,
                                                );
                                                if client_wire == Wire::Messages
                                                    && !messages_search_blocks.is_empty()
                                                {
                                                    crate::messages_web_search::with_result_blocks(
                                                        &mut answer,
                                                        &messages_search_blocks,
                                                    );
                                                }
                                                if client_wire == Wire::Messages
                                                    && crate::anthropic_dsml::lift_message_tool_calls(
                                                        &mut answer,
                                                    )
                                                {
                                                    app.activity.record(
                                                        "route-trace",
                                                        codex_contract::route_trace(
                                                            &client_body,
                                                            crate::anthropic_dsml::TRACE_EVENT,
                                                            json!({
                                                                "model": name,
                                                                "deployment_id": route.id,
                                                                "deployment_order": route.order,
                                                                "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                                "stream": false,
                                                                "frames": 0,
                                                                "calls": answer["content"].as_array().map_or(0, |content| content.iter().filter(|block| block["type"] == "tool_use").count()),
                                                                "marker": true,
                                                                "tail": 0,
                                                                "yielded": {},
                                                            }),
                                                        ),
                                                    );
                                                }
                                                if client_wire == Wire::Messages
                                                    && claude_server_review
                                                {
                                                    crate::claude_auto_mode::ensure_response(
                                                        &mut answer,
                                                    );
                                                }
                                                if client_wire == Wire::Responses {
                                                    web_search_native::sanitize_response_stream_payload(
                                                    &mut answer,
                                                    Some(&client_body),
                                                );
                                                    reasoning_wrapper::sanitize_route_response(
                                                        &mut answer,
                                                    );
                                                    crate::wire_response::apply_codex_usage(
                                                        &mut answer,
                                                        input_token_floor,
                                                        context_window::input_token_upper_bound(
                                                            &headers,
                                                            &client_body,
                                                        ),
                                                    );
                                                }
                                                record_codex_fast_tier_result(
                                                    &app,
                                                    &client_body,
                                                    Some(&answer),
                                                    "success",
                                                    Some(route),
                                                );
                                                Body::from(answer.to_string())
                                            }
                                            Err(_) => Body::from(b),
                                        }
                                    }
                                    Ok(b)
                                        if status.is_success()
                                            && client_wire == Wire::Responses
                                            && content_type.contains("application/json") =>
                                    {
                                        match serde_json::from_slice::<Value>(&b) {
                                            Ok(mut answer) => {
                                                let before_restore = answer.clone();
                                                generation_restore::Restoration::from_request(&client_body)
                                                    .restore_response(&mut answer);
                                                record_reasoning_feedback(
                                                    &app,
                                                    affinity_session.as_deref(),
                                                    name,
                                                    &route.id,
                                                    &route.info["route_key"],
                                                    &crate::affinity::reasoning_ids(
                                                        route_body["input"].as_array(),
                                                    ),
                                                    &answer,
                                                    &thinking_trace_context,
                                                );
                                                let mut changed = answer != before_restore;
                                                changed |= image_inputs::sanitize_response_echoed_request_images(
                                                    &mut answer,
                                                    &client_body,
                                                );
                                                record_codex_fast_tier_result(
                                                    &app,
                                                    &client_body,
                                                    Some(&answer),
                                                    "success",
                                                    Some(route),
                                                );
                                                changed |=
                                                web_search_native::sanitize_response_stream_payload(
                                                    &mut answer,
                                                    Some(&client_body),
                                                );
                                                changed |=
                                                    reasoning_wrapper::sanitize_route_response(
                                                        &mut answer,
                                                    );
                                                changed |= crate::wire_response::apply_codex_usage(
                                                    &mut answer,
                                                    input_token_floor,
                                                    context_window::input_token_upper_bound(
                                                        &headers,
                                                        &client_body,
                                                    ),
                                                );
                                                if operation == "responses"
                                                    && wire == Wire::Responses
                                                    && !streaming
                                                    && capability_state::request_has_image_generation_tool(
                                                        &client_body,
                                                    )
                                                {
                                                    match image_generation::image_generation_response_decision(
                                                        &client_body,
                                                        &answer,
                                                        image_generation_probe_attempted,
                                                    ) {
                                                        image_generation::ImageGenerationResponseDecision::ForcedProbe => {
                                                            if let Some(payload) =
                                                                image_generation::build_forced_image_generation_payload(
                                                                    &mut client_body,
                                                                    false,
                                                                )
                                                            {
                                                                let source = client_body.clone();
                                                                client_body = payload;
                                                                image_generation_probe_attempted = true;
                                                                image_generation_probe_source = Some(source);
                                                                continue 'candidate;
                                                            }
                                                        }
                                                        image_generation::ImageGenerationResponseDecision::Rejected => {
                                                            if let Some(source) =
                                                                image_generation_probe_source.take()
                                                            {
                                                                client_body = source;
                                                            }
                                                            let image_generation_attempts = image_generation::with_incremented_image_generation_tool_fallback_attempts(
                                                                &mut client_body,
                                                            );
                                                            if let Some(key) =
                                                                capability_state::image_tool_unsupported_key(route)
                                                            {
                                                                image_generation::remember_image_generation_tool_unsupported_metadata(
                                                                    &mut client_body,
                                                                    &key,
                                                                );
                                                            }
                                                            if let Some(state) =
                                                                capability_state::remember_image_tool_unsupported(
                                                                    &app, route,
                                                                )
                                                            {
                                                                let expires_at = state["expires_at"]
                                                                    .as_f64()
                                                                    .unwrap_or_default();
                                                                let detected_at = state["detected_at"]
                                                                    .as_f64()
                                                                    .unwrap_or_default();
                                                                app.activity.record(
                                                                    "route-trace",
                                                                    codex_contract::route_trace(
                                                                        &client_body,
                                                                        "image_generation_tool_unsupported_recorded",
                                                                        json!({
                                                                            "model": name,
                                                                            "deployment_id": route.id,
                                                                            "deployment_order": route.order,
                                                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                                            "ttl_seconds": expires_at - detected_at,
                                                                            "expires_at": expires_at,
                                                                            "exception": trace_details::image_generation_runtime_fallback_exception(
                                                                                route, wire
                                                                            )
                                                                        }),
                                                                    ),
                                                                );
                                                            }
                                                            app.activity.record(
                                                                "route-trace",
                                                                codex_contract::route_trace(
                                                                    &client_body,
                                                                    "image_generation_tool_runtime_fallback_next",
                                                                    json!({
                                                                        "model": name,
                                                                        "deployment_id": route.id,
                                                                        "deployment_order": route.order,
                                                                        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                                        "request": trace_details::request_summary_with_origin(
                                                                            &client_body, route, client_wire, wire, &app.settings,
                                                                        gemini_origin.as_ref(),
                                                                        ),
                                                                        "exception": trace_details::image_generation_runtime_fallback_exception(
                                                                            route, wire
                                                                        ),
                                                                        "attempts": image_generation_attempts
                                                                    }),
                                                                ),
                                                            );
                                                            if capability_state::image_generation_tool_all_deployments_unsupported(
                                                                &app, &cfg, &name, &client_body,
                                                            ) {
                                                                image_generation::mark_image_generation_all_deployments_unsupported(
                                                                    &mut client_body,
                                                                );
                                                                app.activity.record(
                                                                    "route-trace",
                                                                    codex_contract::route_trace(
                                                                        &client_body,
                                                                        "image_generation_tool_all_deployments_unsupported",
                                                                        json!({
                                                                            "request": trace_details::request_summary_with_origin(
                                                                                &client_body, route, client_wire, wire, &app.settings,
                                                                            gemini_origin.as_ref(),
                                                                            ),
                                                                            "exception": trace_details::exception_with_reason(
                                                                                route,
                                                                                wire,
                                                                                400,
                                                                                image_generation::image_generation_tool_unavailable_message(&app, &cfg).as_bytes(),
                                                                                trace_details::IMAGE_GENERATION_TOOL_ALL_DEPLOYMENTS_UNSUPPORTED_REASON,
                                                                            ),
                                                                            "attempts": image_generation::request_image_generation_tool_fallback_attempts(&client_body)
                                                                        }),
                                                                    ),
                                                                );
                                                            }
                                                            last = Some(
                                                                (
                                                                    StatusCode::BAD_REQUEST,
                                                                    Json(json!({"error":{
                                                                        "type":"invalid_request_error",
                                                                        "code":"image_generation_tool_unavailable",
                                                                        "message": image_generation::image_generation_tool_unavailable_message(&app, &cfg)
                                                                    }})),
                                                                )
                                                                    .into_response(),
                                                            );
                                                            break 'candidate;
                                                        }
                                                        image_generation::ImageGenerationResponseDecision::Continue => {}
                                                    }
                                                }
                                                if changed {
                                                    Body::from(answer.to_string())
                                                } else {
                                                    Body::from(b)
                                                }
                                            }
                                            _ => Body::from(b),
                                        }
                                    }
                                    Ok(b) => {
                                        if status.is_success()
                                            && content_type.contains("application/json")
                                            && let Ok(mut value) =
                                                serde_json::from_slice::<Value>(&b)
                                        {
                                            let mut changed =
                                                image_inputs::sanitize_response_echoed_request_images(
                                                    &mut value,
                                                    &client_body,
                                                );
                                            if wire == Wire::Chat
                                                && let Some(notice) = workbuddy_paid_notice.as_deref()
                                            {
                                                workbuddy::prepend_chat_notice(&mut value, notice);
                                                changed = true;
                                            }
                                            if client_wire == Wire::Messages
                                                && !messages_search_blocks.is_empty()
                                            {
                                                changed |=
                                                    crate::messages_web_search::with_result_blocks(
                                                        &mut value,
                                                        &messages_search_blocks,
                                                    );
                                            }
                                            if client_wire == Wire::Messages
                                                && crate::anthropic_dsml::lift_message_tool_calls(
                                                    &mut value,
                                                )
                                            {
                                                changed = true;
                                                app.activity.record(
                                                    "route-trace",
                                                    codex_contract::route_trace(
                                                        &client_body,
                                                        crate::anthropic_dsml::TRACE_EVENT,
                                                        json!({
                                                            "model": name,
                                                            "deployment_id": route.id,
                                                            "deployment_order": route.order,
                                                            "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
                                                            "stream": false,
                                                            "frames": 0,
                                                            "calls": value["content"].as_array().map_or(0, |content| content.iter().filter(|block| block["type"] == "tool_use").count()),
                                                            "marker": true,
                                                            "tail": 0,
                                                            "yielded": {},
                                                        }),
                                                    ),
                                                );
                                            }
                                            if client_wire == Wire::Messages
                                                && claude_server_review
                                            {
                                                changed |= crate::claude_auto_mode::ensure_response(
                                                    &mut value,
                                                );
                                            }
                                            if changed {
                                                Body::from(value.to_string())
                                            } else {
                                                Body::from(b)
                                            }
                                        } else {
                                            Body::from(b)
                                        }
                                    }
                                    Err(error) => {
                                        let (status, message) = if error.is_timeout() {
                                            (
                                                StatusCode::GATEWAY_TIMEOUT,
                                                "Upstream response timeout",
                                            )
                                        } else {
                                            (
                                                StatusCode::BAD_GATEWAY,
                                                "Upstream response interrupted",
                                            )
                                        };
                                        return (status, message).into_response();
                                    }
                                }
                            };
                            drop(permit_guard.take());
                            if !status.is_success()
                                && let Some(exhausted) = image_generation_exhausted_response(
                                    &app,
                                    &cfg,
                                    name,
                                    &mut client_body,
                                )
                            {
                                return exhausted;
                            }
                            return response
                                .body(body)
                                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
                        }
                    }
                    if !groups.is_empty() || deferred_peers.is_empty() {
                        continue 'groups;
                    }
                    // A hedge can start before the next peer leaves cooldown.
                    // Wait without holding a slot, then rerun all route filters.
                    let wait_for_first_route = last.is_none()
                        && (sibling && !claims.sibling_started() && !claims.is_empty()
                            || !sibling && !streaming && claims.is_empty())
                        && recovery::allows_poll(&app.settings, 503, false);
                    if (balance_refused || wait_for_first_route)
                        && let Some(group) = poll::wait_for_peer(
                            &app, &cfg, &client_body, &claims, &mut deferred_peers,
                            *recovery_started.get_or_insert_with(Instant::now),
                        ).await
                    {
                        deferred_peers.retain(|route| route.name != group);
                        visited.remove(group);
                        groups.push_back(group);
                    }
                }
                let refused = audio_refused.lock().unwrap().clone();
                if client_has_audio && audio::all_refused(&app, &cfg, name, &refused) {
                    if !audio_compaction {
                        return audio::unavailable_response(&client_body, client_wire);
                    }
                    if last.is_none() {
                        last = Some(audio::failure_response(
                            &client_body,
                            client_wire,
                            streaming,
                            audio::REFUSAL_MESSAGE,
                        ));
                    }
                }
                if let Some(exhausted) =
                    image_generation_exhausted_response(&app, &cfg, name, &mut client_body)
                {
                    return exhausted;
                }
                last.unwrap_or_else(|| {
                    record_pre_route_request_failure(
                        &app,
                        &request_path,
                        "no-available-deployment",
                    );
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"No healthy deployment available"}})),
                    )
                        .into_response()
                })
                }
                .await;
                request_log::attach(response, request_attempt)
            }
        },
    );
    // Only the request and its returned work own retries; the dispatcher must
    // never own the callbacks that capture it.
    let streaming_retry = if streaming
        && gemini_client.is_none()
        && streaming_error_fallback::supports(&client_body)
        && !streaming_error_fallback::already_attempted(&client_body)
        && streaming_error_fallback::build_payload(&client_body, client_wire, false).is_some()
    {
        let dispatch_retry = dispatch_once.clone();
        let retry_claims = std::sync::Arc::new(hedge::Claims::default());
        let retry: stream::StreamingRetry =
            std::sync::Arc::new(move |failed_route: &str, body_override: Option<Value>| {
                let dispatch_retry = dispatch_retry.clone();
                let retry_claims = retry_claims.clone();
                let failed_route = failed_route.to_owned();
                Box::pin(async move {
                    let continuation = body_override.is_some();
                    let claims = if continuation {
                        std::sync::Arc::new(hedge::Claims::default())
                    } else {
                        retry_claims
                    };
                    // The dispatcher already claims the route it selected.  Claiming
                    // here is idempotent for recursive retries and keeps the failed
                    // first route excluded on the initial hop.
                    if !continuation {
                        claims.try_claim(&failed_route, false);
                    }
                    let response =
                        dispatch_retry(claims.clone(), body_override, false, false).await;
                    let selected = claims.snapshot().last().cloned();
                    (response, selected)
                })
            });
        let _ = streaming_retry_slot.set(&retry);
        Some(retry)
    } else {
        None
    };
    let system_prompt_retry = if client_wire == Wire::Chat
        && operation == "chat/completions"
        && gemini_client.is_none()
        && streaming_error_fallback::build_payload(&client_body, client_wire, true).is_some()
    {
        let dispatch_retry = dispatch_once.clone();
        let retry: stream::StreamingRetry =
            std::sync::Arc::new(move |_failed_route: &str, body_override: Option<Value>| {
                let dispatch_retry = dispatch_retry.clone();
                Box::pin(async move {
                    let claims = std::sync::Arc::new(hedge::Claims::default());
                    let response =
                        dispatch_retry(claims.clone(), body_override, false, false).await;
                    let selected = claims.snapshot().last().cloned();
                    (response, selected)
                })
            });
        let _ = system_prompt_retry_slot.set(&retry);
        Some(retry)
    } else {
        None
    };
    let retry_roots = (streaming_retry, system_prompt_retry);
    let generation_followup: generation_runtime::FollowupDispatch = std::sync::Arc::new({
        let dispatch_once = dispatch_once.clone();
        let retry_roots = retry_roots.clone();
        let generation_is_gemini = dispatch_generation_is_gemini;
        move |body: Value| {
            let dispatch_once = dispatch_once.clone();
            let retry_roots = retry_roots.clone();
            Box::pin(async move {
                let _retry_roots = retry_roots;
                let dispatch_body = body;
                let response = dispatch_once(
                    std::sync::Arc::new(hedge::Claims::default()),
                    Some(dispatch_body),
                    true,
                    false,
                )
                .await;
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024)
                    .await
                    .map_err(|_| {
                        generation_runtime::FollowupFailure::message(
                            StatusCode::BAD_GATEWAY,
                            "Generation follow-up response was interrupted",
                        )
                    })?;
                if status.is_success() {
                    let mut payload = serde_json::from_slice::<Value>(&bytes).map_err(|error| {
                        let payload = json!({
                            "error": {
                                "message": format!("Generation follow-up returned invalid JSON: {error}"),
                                "type": "internal_server_error",
                                "param": null,
                                "code": "internal_server_error",
                            }
                        });
                        generation_runtime::FollowupFailure::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            payload,
                        )
                    })?;
                    if generation_is_gemini {
                        if gemini_native::is_generate_content_response(&payload) {
                            gemini_native::normalize_response(&mut payload);
                        } else {
                            payload = gemini_adapter::completion_to_generate_content(&payload)
                                .map_err(|error| {
                                    generation_runtime::FollowupFailure::new(
                                        StatusCode::from_u16(error.status_code)
                                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                                        error.error_body(),
                                    )
                                })?;
                        }
                    }
                    return Ok(payload);
                }
                let payload = serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| {
                    let message = String::from_utf8_lossy(&bytes).trim().to_owned();
                    json!({"error":{"message": if message.is_empty() {
                        format!("Generation follow-up failed with HTTP {status}")
                    } else {
                        message
                    }}})
                });
                Err(generation_runtime::FollowupFailure::new(status, payload))
            })
        }
    });
    let _ = generation_followup_slot.set(std::sync::Arc::downgrade(&generation_followup));
    let recovery_eligible = pinned.is_none()
        && streaming
        && upload.is_none()
        && !direct
        && !media
        && !native_operation
        && !search
        && client_wire != Wire::Images
        && !client_body["litellm_metadata"]["route_recovery_poll_attempt"]
            .as_bool()
            .unwrap_or(false)
        && !client_body["metadata"]["route_recovery_poll_attempt"]
            .as_bool()
            .unwrap_or(false);
    let recovery_request_id = context_window::request_id(&client_body);
    let recovery_timeout = timers.start_limit().map(|limit| limit.as_secs_f64());
    let deliver_model_name = name.clone();
    let dispatch = {
        let dispatch_once = dispatch_once.clone();
        // Heartbeats can return the HTTP response before this future finishes.
        // Keep follow-ups and both retries rooted through deferred dispatch.
        let generation_followup = generation_followup.clone();
        let primary_request_log_slot = request_log_slot.clone();
        async move {
            let claims = std::sync::Arc::new(hedge::Claims::default());
            let response = if let Some(delay) = hedge_delay {
                let mut primary = Box::pin(dispatch_once(claims.clone(), None, false, false));
                let ready = loop {
                    if let Ok(response) = tokio::time::timeout(delay, &mut primary).await {
                        break Some(response);
                    }
                    let collecting = messages
                        && !streaming
                        && primary_request_log_slot
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|attempt| attempt.collecting_within(delay));
                    if !collecting {
                        break None;
                    }
                };
                if let Some(response) = ready {
                    response
                } else {
                    let mut sibling = Box::pin(dispatch_once(claims.clone(), None, false, true));
                    tokio::select! {
                        response = &mut sibling => {
                            if response.status().is_success() {
                                // Messages may still collect a complete body after headers.
                                // Chat and Responses dispatches await a usable stream opening.
                                let lost_primary = primary_request_log_slot
                                    .lock().unwrap()
                                    .as_ref()
                                    .and_then(|attempt| attempt.pending_hedge_route(messages));
                                if let Some(id) = lost_primary
                                    && let Some(route) =
                                        cfg.routes.iter().find(|route| route.id == id)
                                {
                                    let _ = recovery::record(
                                        &app.settings,
                                        route,
                                        recovery::Failure::HedgeLoss,
                                        compact,
                                        cfg.group_deployment_count(&route.name),
                                        Some(&recovery::CooldownTrace { activity: &app.activity, body: &client_body, exception: None }),
                                    );
                                }
                                response
                            } else {
                                primary.await
                            }
                        }
                        response = &mut primary => {
                            // A sleeping hedge has no upstream result and must not
                            // delay or replace a terminal refusal from the primary.
                            if response.status().is_success() || (hedge_messages && !claims.sibling_started()) {
                                response
                            } else {
                                sibling.await
                            }
                        }
                    }
                }
            } else {
                dispatch_once(claims.clone(), None, false, false).await
            };
            let status = response.status();
            let local_timeout = response.extensions().get::<LocalStreamTimeout>().is_some();
            if !recovery_eligible || status.is_success() {
                return response;
            }
            let (max_recovery, poll_interval) = poll::limits(&app.settings, &client_body);
            if max_recovery.is_zero() {
                return response;
            }
            let balance_gate = crate::relay::balance::Gate::load(&app);
            let matching: Vec<_> = cfg
                .routes
                .iter()
                .filter(|route| {
                    route.name == name
                        && !route.realtime()
                        && !balance_gate.blocks(&cfg, route)
                        && file_owner.as_ref().is_none_or(|owner| owner.matches(route))
                        && if audio_generation {
                            route.audio
                        } else if video {
                            route.video()
                        } else if client_wire == Wire::Images && !operation.starts_with("audio/") {
                            route.image() && !route.video()
                        } else {
                            !route.video()
                                && !route.audio
                                && (!route.image() || image_generation_tool_request)
                        }
                })
                .collect();
            if matching.is_empty() {
                return response;
            }
            // Read the opening refusal once: a station-channel refusal is
            // retried on this route (no cooldown is recorded for it), and a
            // refusal about the body ends after its first round.  Both are
            // classes the status-only gate below would never open the poll
            // for, so the body itself has to decide them.
            let mut response = response;
            let opening_retry_after = recovery::retry_after_header(response.headers());
            let opening_bytes = {
                let (parts, body) = response.into_parts();
                let bytes = tokio::time::timeout(
                    Duration::from_secs(5),
                    axum::body::to_bytes(body, 16 * 1024 * 1024),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
                response = Response::from_parts(parts, Body::from(bytes.clone()));
                bytes.to_vec()
            };
            if streaming_recovery::request_body_size_rejected(&client_body) {
                app.activity.record(
                    "route-trace",
                    codex_contract::route_trace(
                        &client_body,
                        "route_recovery_poll_body_size_rejected",
                        json!({"status_code": status.as_u16()}),
                    ),
                );
                return response;
            }
            let single_route_group = matching.len() == 1;
            let opening_eligible = streaming_error_fallback::is_eligible_response(
                status.as_u16(),
                &opening_bytes,
                &client_body,
            );
            if !opening_eligible
                || trace_details::trace_reason(status.as_u16(), &opening_bytes)
                    == "upstream-input-modality-unsupported"
            {
                app.activity.record(
                    "route-trace",
                    codex_contract::route_trace(
                        &client_body,
                        "route_recovery_poll_not_actionable",
                        json!({"status_code": status.as_u16()}),
                    ),
                );
                return response;
            }
            let channel_refused_single_route = single_route_group
                && streaming_recovery::upstream_channel_refused(status.as_u16(), &opening_bytes)
                && opening_eligible;
            let refusal_about_the_body = single_route_group
                && opening_eligible
                && streaming_recovery::refusal_about_the_request_body(
                    status.as_u16(),
                    &opening_bytes,
                );
            if !(matches!(status.as_u16(), 408 | 429) || status.is_server_error())
                && !channel_refused_single_route
                && !refusal_about_the_body
            {
                return response;
            }
            let claimed = claims.snapshot();
            let last_network = claimed
                .last()
                .and_then(|id| matching.iter().find(|route| route.id == *id))
                .is_some_and(|route| route.state.lock().unwrap().network_failure);
            let now = Instant::now();
            let all_cooling = matching.iter().all(|route| {
                route
                    .state
                    .lock()
                    .unwrap()
                    .until
                    .is_some_and(|until| until > now)
            });
            let any_cooling = matching.iter().any(|route| {
                route
                    .state
                    .lock()
                    .unwrap()
                    .until
                    .is_some_and(|until| until > now)
            });
            let network = last_network
                || (all_cooling
                    && matching
                        .iter()
                        .any(|route| route.state.lock().unwrap().network_failure));
            // A local stream timeout on a sole-route group is this router's
            // own watchdog, not an upstream park: retry the route at the
            // ordinary poll interval without waiting out a cooldown.
            let single_route_local_timeout = local_timeout && matching.len() == 1;
            if !all_cooling
                && !any_cooling
                && !network
                && !single_route_local_timeout
                && !channel_refused_single_route
                && !refusal_about_the_body
            {
                return response;
            }
            if !recovery::allows_poll(&app.settings, status.as_u16(), network) {
                return response;
            }
            let initial_phase = if network { "network" } else { "cooldown" };
            let deadline = (!network).then(|| tokio::time::Instant::now() + max_recovery);
            let recovery_key = recovery::route_recovery_key(
                recovery_request_id.as_deref(),
                affinity_session.as_deref(),
                &name,
            );
            let initial_route = claimed
                .last()
                .and_then(|id| matching.iter().find(|route| route.id == *id))
                .or_else(|| matching.first())
                .copied();
            let initial_remaining = all_cooling.then(|| {
                matching
                    .iter()
                    .filter_map(|route| {
                        route
                            .state
                            .lock()
                            .unwrap()
                            .until
                            .map(|until| until.saturating_duration_since(now).as_secs_f64())
                    })
                    .fold(f64::INFINITY, f64::min)
            });
            // A Messages recovery owns its own upstream attempts. Close the
            // failed opening attempt before the downstream stream is reused.
            if client_wire == Wire::Messages
                && let Some(attempt) = response.extensions().get::<request_log::AttemptExtension>()
            {
                attempt.0.http_failure(status.as_u16(), &opening_bytes);
            }
            let recovery_started = tokio::time::Instant::now();
            let mut recovery_state_key = recovery::upsert_route_recovery_with_details(
                &app.settings,
                recovery::RouteRecoveryRecord {
                    key: &recovery_key,
                    status: if all_cooling { "waiting" } else { "polling" },
                    request_id: recovery_request_id.as_deref(),
                    session: affinity_session.as_deref(),
                    model_group: &name,
                    attempt: 0,
                    max_poll_seconds: max_recovery.as_secs_f64(),
                    poll_interval_seconds: poll_interval.as_secs_f64(),
                    attempt_timeout_seconds: recovery_timeout,
                    target_order: None,
                    elapsed_seconds: Some(0.0),
                    remaining_poll_seconds: Some(max_recovery.as_secs_f64()),
                    status_code: status.as_u16(),
                    network,
                    route: initial_route,
                    cooldown_remaining_seconds: initial_remaining,
                    cooldown_deployments: None,
                    request: initial_route.map(|route| {
                        trace_details::request_summary_with_origin(
                            &client_body,
                            route,
                            client_wire,
                            client_wire,
                            &app.settings,
                            gemini_recovery_origin.as_ref(),
                        )
                    }),
                },
                recovery::recovery_diagnostic_with_text(
                    status.as_u16(),
                    network,
                    &String::from_utf8_lossy(&opening_bytes),
                    recovery::quota_reset_horizon_seconds(&app.settings),
                    opening_retry_after,
                ),
                initial_route.map(|route| {
                    trace_details::exception_for(
                        route,
                        client_wire,
                        status.as_u16(),
                        &opening_bytes,
                        &app.settings,
                        opening_retry_after,
                    )
                }),
            );
            let mut recovery_attempt = 0_u64;
            let recovery_poll_body = client_body.clone();
            let body = async_stream::stream! {
                let _retry_roots = retry_roots;
                let _generation_followup = generation_followup;
                let mut network = network;
                let mut deadline = deadline;
                let mut router_cooldown_waits = 0_u32;
                let mut router_cooldown_delay_seconds = 0.0_f64;
                let mut single_route_empty_pool_rounds = 0_u32;
                let mut probe_body = recovery_poll_body;
                if let Some(object) = probe_body.as_object_mut() {
                    let metadata = object
                        .entry("litellm_metadata".to_owned())
                        .or_insert_with(|| json!({}));
                    if let Some(metadata) = metadata.as_object_mut() {
                        metadata.insert(
                            "route_recovery_poll_attempt".into(),
                            Value::Bool(true),
                        );
                    }
                }
                let mut last_probe_no_deployments = false;
                let mut last_probe_order: Option<f64> = None;
                let channel_refused_single_route = channel_refused_single_route;
                let refusal_about_the_body = refusal_about_the_body;
                let opening_bytes = opening_bytes;
                let mut last_diagnostic_status = status.as_u16();
                let mut last_diagnostic_text = String::from_utf8_lossy(&opening_bytes).into_owned();
                let mut last_retry_after = opening_retry_after;
                let quota_reset_horizon_seconds = recovery::quota_reset_horizon_seconds(&app.settings);
                app.activity.record(
                    "route-trace",
                    codex_contract::route_trace(
                        &probe_body,
                        "route_recovery_poll_start",
                        json!({
                            "max_poll_seconds": max_recovery.as_secs_f64(),
                            "poll_interval_seconds": poll_interval.as_secs_f64(),
                        }),
                    ),
                );
                if let Some(key) = recovery_state_key.as_deref() {
                    recovery::touch_route_recovery(&app.settings, key);
                }
                yield Ok::<axum::body::Bytes, axum::Error>(
                    streaming_recovery::keepalive(client_wire, 0, initial_phase)
                );
                loop {
                    let balance_gate = crate::relay::balance::Gate::load(&app);
                    let routes: Vec<_> = cfg
                        .routes
                        .iter()
                        .filter(|route| {
                            route.name == name
                                && !route.realtime()
                                && !balance_gate.blocks(&cfg, route)
                                && file_owner.as_ref().is_none_or(|owner| owner.matches(route))
                                && if audio_generation {
                                    route.audio
                                } else if video {
                                    route.video()
                                } else if client_wire == Wire::Images
                                    && !operation.starts_with("audio/")
                                {
                                    route.image() && !route.video()
                                } else {
                                    !route.video()
                                        && !route.audio
                                        && (!route.image() || image_generation_tool_request)
                                }
                        })
                        .collect();
                    if routes.is_empty() {
                        recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                        let error = json!({
                            "type":"api_error",
                            "code":"route_recovery_exhausted",
                            "message":"No deployment remains available for recovery"
                        });
                        yield Ok(stream::terminal(client_wire, error, None));
                        return;
                    }
                    let now = Instant::now();
                    let cooled: Vec<_> = routes
                        .iter()
                        .filter_map(|route| {
                            let health = route.state.lock().unwrap();
                            health
                                .until
                                .filter(|until| *until > now)
                                .map(|until| (until, health.network_failure))
                        })
                        .collect();
                    if cooled.len() == routes.len() {
                        if deadline.is_some_and(|deadline| {
                            tokio::time::Instant::now() >= deadline
                        }) {
                            app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &probe_body,
                                    "route_recovery_poll_max_duration_reached",
                                    json!({
                                        "poll_attempts": recovery_attempt,
                                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                        "max_poll_seconds": max_recovery.as_secs_f64(),
                                    }),
                                ),
                            );
                            recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                            let error = json!({
                                "type":"api_error",
                                "code":"route_recovery_timeout",
                                "message":"Every route remained unavailable for the recovery window"
                            });
                            yield Ok(stream::terminal(client_wire, error, None));
                            return;
                        }
                        if cooled.iter().any(|(_, network_failure)| *network_failure) {
                            network = true;
                            deadline = None;
                        }
                        let earliest = cooled
                            .iter()
                            .map(|(until, _)| *until)
                            .min()
                            .unwrap();
                        let remaining = earliest
                            .saturating_duration_since(Instant::now())
                            .as_secs_f64();
                        let cooldown_deployment_values =
                            recovery::cooldown_deployment_trace_entries(&routes, Instant::now());
                        let cooldown_until_epoch = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs_f64()
                            + remaining;
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_waiting_for_cooldown",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "cooldown_until": cooldown_until_epoch,
                                    "cooldown_remaining_seconds": remaining,
                                    "cooldown_deployments": cooldown_deployment_values,
                                }),
                            ),
                        );
                        let route = claimed
                            .last()
                            .and_then(|id| routes.iter().find(|route| route.id == *id))
                            .or_else(|| routes.first())
                            .copied();
                        let record = recovery::RouteRecoveryRecord {
                            key: &recovery_key,
                            status: "waiting",
                            request_id: recovery_request_id.as_deref(),
                            session: affinity_session.as_deref(),
                            model_group: &name,
                            attempt: recovery_attempt,
                            max_poll_seconds: max_recovery.as_secs_f64(),
                            poll_interval_seconds: poll_interval.as_secs_f64(),
                            attempt_timeout_seconds: recovery_timeout,
                            target_order: crate::responses_request::request_target_order(Some(&probe_body)),
                            elapsed_seconds: Some(recovery_started.elapsed().as_secs_f64()),
                            remaining_poll_seconds: deadline.map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64()),
                            status_code: status.as_u16(),
                            network,
                            route,
                            cooldown_remaining_seconds: Some(remaining),
                            cooldown_deployments: Some(cooldown_deployment_values),
                            request: route.map(|route| {
                                trace_details::request_summary_with_origin(
                                    &probe_body,
                                    route,
                                    client_wire,
                                    client_wire,
                                    &app.settings,
                                gemini_recovery_origin.as_ref(),
                                )
                            }),
                        };
                        if let Some(new_key) = recovery::upsert_route_recovery_with_details(
                            &app.settings,
                            record,
                            recovery::recovery_diagnostic_with_text(
                                last_diagnostic_status,
                                network,
                                &last_diagnostic_text,
                                quota_reset_horizon_seconds,
                                last_retry_after,
                            ),
                            route.map(|route| {
                                trace_details::exception_for(
                                    route,
                                    client_wire,
                                    last_diagnostic_status,
                                    last_diagnostic_text.as_bytes(),
                                    &app.settings,
                                    last_retry_after,
                                )
                            }),
                        ) {
                            recovery_state_key = Some(new_key);
                        }
                        let mut wait = poll_interval.min(
                            earliest.saturating_duration_since(Instant::now())
                        );
                        if let Some(deadline) = deadline {
                            wait = wait.min(
                                deadline.saturating_duration_since(tokio::time::Instant::now())
                            );
                        }
                        if wait.is_zero() {
                            wait = Duration::from_millis(1);
                        }
                        let mut sleeps = Box::pin(
                            streaming_recovery::sleep_route_recovery_poll_interval(
                                wait.as_secs_f64(),
                                recovery_attempt,
                                client_wire,
                                "cooldown",
                                true,
                            )
                        );
                        while let Some(chunk) = sleeps.next().await {
                            if let Some(key) = recovery_state_key.as_deref() {
                                recovery::touch_route_recovery(&app.settings, key);
                            }
                            yield Ok(chunk);
                        }
                        continue;
                    }
                    if deadline.is_some_and(|deadline| {
                        tokio::time::Instant::now() >= deadline
                    }) {
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_max_duration_reached",
                                json!({
                                    "poll_attempts": recovery_attempt,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    "max_poll_seconds": max_recovery.as_secs_f64(),
                                }),
                            ),
                        );
                        recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                        let error = json!({
                            "type":"api_error",
                            "code":"route_recovery_timeout",
                            "message":"No route recovered before the recovery window closed"
                        });
                        yield Ok(stream::terminal(client_wire, error, None));
                        return;
                    }
                    if channel_refused_single_route {
                        // A station-channel refusal is retried on this route:
                        // release this request's own exclusions and target
                        // order, or the round answers locally out of its own
                        // exclusion and never reaches an upstream.
                        streaming_recovery::reset_route_exhaustion_retry_state(
                            &mut probe_body,
                            None,
                            false,
                            false,
                            false,
                        );
                    }
                    recovery_attempt += 1;
                    if last_probe_no_deployments && recovery_attempt > 1 {
                        let orders = streaming_recovery::configured_retry_orders(
                            cfg.routes
                                .iter()
                                .filter(|route| route.name == name)
                                .map(|route| route.retry_order),
                        );
                        let previous_order = last_probe_order.or_else(|| {
                            crate::responses_request::request_target_order(Some(&probe_body))
                        });
                        let next_order =
                            streaming_recovery::next_configured_order(&orders, previous_order);
                        let mut excluded_deployment_ids: Vec<String> =
                            crate::responses_request::request_excluded_deployment_ids(Some(
                                &probe_body,
                            ))
                            .into_iter()
                            .collect();
                        excluded_deployment_ids.sort();
                        streaming_recovery::reset_route_exhaustion_retry_state(
                            &mut probe_body,
                            None,
                            false,
                            false,
                            false,
                        );
                        if let Some(order) = next_order
                            && let Some(object) = probe_body.as_object_mut()
                        {
                            object.insert("_target_order".into(), json!(order));
                        }
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_route_pool_reset",
                                json!({
                                    "model": name,
                                    "poll_attempt": recovery_attempt,
                                    "next_target_order": next_order,
                                    "excluded_deployment_ids": excluded_deployment_ids,
                                }),
                            ),
                        );
                    }
                    if let Some(new_key) = recovery::upsert_route_recovery_with_details(
                        &app.settings,
                        recovery::RouteRecoveryRecord {
                            key: &recovery_key,
                            status: "polling",
                            request_id: recovery_request_id.as_deref(),
                            session: affinity_session.as_deref(),
                            model_group: &name,
                            attempt: recovery_attempt,
                            max_poll_seconds: max_recovery.as_secs_f64(),
                            poll_interval_seconds: poll_interval.as_secs_f64(),
                            attempt_timeout_seconds: recovery_timeout,
                            target_order: crate::responses_request::request_target_order(Some(&probe_body)),
                            elapsed_seconds: Some(recovery_started.elapsed().as_secs_f64()),
                            remaining_poll_seconds: deadline.map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64()),
                            status_code: status.as_u16(),
                            network,
                            route: routes.first().copied(),
                            cooldown_remaining_seconds: None,
                            cooldown_deployments: None,
                            request: routes.first().copied().map(|route| {
                                trace_details::request_summary_with_origin(
                                    &probe_body,
                                    route,
                                    client_wire,
                                    client_wire,
                                    &app.settings,
                                gemini_recovery_origin.as_ref(),
                                )
                            }),
                        },
                        recovery::recovery_diagnostic_with_text(
                            last_diagnostic_status,
                            network,
                            &last_diagnostic_text,
                            quota_reset_horizon_seconds,
                            last_retry_after,
                        ),
                        routes.first().copied().map(|route| {
                            trace_details::exception_for(
                                route,
                                client_wire,
                                last_diagnostic_status,
                                last_diagnostic_text.as_bytes(),
                                &app.settings,
                                last_retry_after,
                            )
                        }),
                    ) {
                        recovery_state_key = Some(new_key);
                    }
                    app.activity.record(
                        "route-trace",
                        codex_contract::route_trace(
                            &probe_body,
                            "route_recovery_poll_attempt_start",
                            json!({
                                "poll_attempt": recovery_attempt,
                                "target_order": crate::responses_request::request_target_order(Some(&probe_body)),
                                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                "remaining_poll_seconds": deadline.map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64()),
                            }),
                        ),
                    );
                    // The attempt's own start budget (the original
                    // attempt_deadline): it bounds how long this round waits
                    // for its first byte.  Once a frame has arrived the idle
                    // watchdog owns the clock.  On later rounds the remaining
                    // recovery window caps it.
                    let attempt_started_at = tokio::time::Instant::now();
                    let mut attempt_timeout_seconds = recovery_timeout.unwrap_or(0.0);
                    if let Some(deadline) = deadline
                        && recovery_attempt > 1
                    {
                        let remaining_poll_seconds = deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .as_secs_f64();
                        attempt_timeout_seconds = if attempt_timeout_seconds > 0.0 {
                            attempt_timeout_seconds.min(remaining_poll_seconds)
                        } else {
                            remaining_poll_seconds
                        };
                    }
                    let attempt_deadline = (attempt_timeout_seconds > 0.0).then(|| {
                        attempt_started_at + Duration::from_secs_f64(attempt_timeout_seconds)
                    });
                    let excluded_before_attempt =
                        crate::responses_request::request_excluded_deployment_ids(Some(
                            &probe_body,
                        ));
                    let probe_claims = std::sync::Arc::new(hedge::Claims::default());
                    let mut probe = Box::pin(dispatch_once(
                        probe_claims.clone(),
                        Some(probe_body.clone()),
                        false,
                        false,
                    ));
                    let probe_interval =
                        Duration::from_secs_f64(streaming_recovery::keepalive_seconds());
                    let probe = loop {
                        match tokio::time::timeout(probe_interval, probe.as_mut()).await {
                            Ok(probe) => break probe,
                            Err(_) => {
                                if let Some(key) = recovery_state_key.as_deref() {
                                    recovery::touch_route_recovery(&app.settings, key);
                                }
                                yield Ok(streaming_recovery::keepalive(
                                    client_wire,
                                    recovery_attempt,
                                    "attempt",
                                ));
                            }
                        }
                    };
                    let messages_attempt = client_wire == Wire::Messages;
                    let probe = if messages_attempt {
                        request_log::finalize_response(probe).await
                    } else {
                        probe
                    };
                    if probe.status().is_success() {
                        // A successful response is a route-recovery attempt,
                        // not yet a delivered answer.  The original
                        // route-recovery poll attempt buffers until the client
                        // can read its first deliverable event; an attempt
                        // that ends without one is empty and the poll schedules
                        // the next round.
                        let gemini_attempt = gemini_recovery_origin.is_some();
                        let body = probe.into_body();
                        let mut chunks = if gemini_attempt {
                            gemini_adapter::recovery_frames(body)
                        } else {
                            body
                        }.into_data_stream();
                        let mut buffered: Vec<axum::body::Bytes> = Vec::new();
                        let mut started_delivery = false;
                        let mut saw_chunk = false;
                        let mut saw_terminal = false;
                        let mut attempt_failure: Option<(
                            String,
                            bool,
                            Option<streaming_recovery::StreamChunkError>,
                        )> = None;
                        let mut attempt_empty = false;
                        let mut attempt_timeout = false;
                        let responses_attempt = client_wire == Wire::Responses;
                        loop {
                            let deadline_open = if responses_attempt || messages_attempt {
                                !started_delivery
                            } else {
                                !saw_chunk
                            };
                            let mut wait = probe_interval;
                            if deadline_open
                                && let Some(deadline) = attempt_deadline
                            {
                                let remaining = deadline
                                    .saturating_duration_since(tokio::time::Instant::now());
                                if remaining.is_zero() {
                                    attempt_timeout = true;
                                    break;
                                }
                                wait = wait.min(remaining);
                            }
                            match tokio::time::timeout(wait, chunks.next()).await {
                                Err(_) => {
                                    if deadline_open
                                        && attempt_deadline.is_some_and(|deadline| {
                                            tokio::time::Instant::now() >= deadline
                                        })
                                    {
                                        attempt_timeout = true;
                                        break;
                                    }
                                    if let Some(key) = recovery_state_key.as_deref() {
                                        recovery::touch_route_recovery(&app.settings, key);
                                    }
                                    yield Ok(streaming_recovery::keepalive(
                                        client_wire,
                                        recovery_attempt,
                                        "attempt",
                                    ));
                                }
                                Ok(None) => {
                                    if responses_attempt {
                                        if started_delivery {
                                            break;
                                        }
                                        attempt_empty = true;
                                    } else if saw_terminal {
                                        break;
                                    } else {
                                        attempt_failure =
                                            Some(("native_stream_incomplete".into(), true, None));
                                    }
                                    break;
                                }
                                Ok(Some(Err(_error))) => {
                                    attempt_failure =
                                        Some(("upstream_stream_read_error".into(), true, None));
                                    break;
                                }
                                Ok(Some(Ok(bytes))) => {
                                    let event = if gemini_attempt {
                                        chat_payload(&bytes)
                                    } else {
                                        replay::frame_json(&bytes)
                                    };
                                    if messages_attempt && started_delivery {
                                        if event.as_ref().is_some_and(|event| event["type"] == "error" || !event["error"].is_null()) {
                                            recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                                            yield Ok(bytes);
                                            return;
                                        }
                                        if route_recovery_native_terminal(&bytes, client_wire) {
                                            buffered.push(bytes);
                                            break;
                                        }
                                        yield Ok(bytes);
                                        continue;
                                    }
                                    if let Some(event) = &event
                                        && let Some(error) =
                                            streaming_recovery::stream_chunk_error(event)
                                    {
                                        if !responses_attempt && saw_terminal {
                                            break;
                                        }
                                        attempt_failure = Some((
                                            error.reason.clone(),
                                            streaming_recovery::stream_chunk_error_keep_going_for(
                                                &error,
                                                &app.settings,
                                            ),
                                            Some(error),
                                        ));
                                        break;
                                    }
                                    if responses_attempt {
                                        if started_delivery {
                                            yield Ok(bytes);
                                            if event.as_ref().is_some_and(
                                                responses_terminal::is_completed_event,
                                            ) {
                                                break;
                                            }
                                            continue;
                                        }
                                        buffered.push(bytes.clone());
                                        if event.as_ref().is_some_and(
                                            responses_terminal::is_incomplete_terminal,
                                        ) {
                                            attempt_failure =
                                                Some(("responses_stream_incomplete".into(), true, None));
                                            break;
                                        }
                                        if !streaming_recovery::route_recovery_chunk_is_deliverable(
                                            &bytes,
                                            &probe_body,
                                        ) {
                                            continue;
                                        }
                                        started_delivery = true;
                                        for chunk in buffered.drain(..) {
                                            yield Ok(chunk);
                                        }
                                        if event.as_ref().is_some_and(
                                            responses_terminal::is_completed_event,
                                        ) {
                                            break;
                                        }
                                    } else if messages_attempt {
                                        let visible = stream::visible_messages_output(&bytes);
                                        let terminal = route_recovery_native_terminal(&bytes, client_wire);
                                        buffered.push(bytes);
                                        if terminal {
                                            break;
                                        }
                                        if visible {
                                            started_delivery = true;
                                            for chunk in buffered.drain(..) {
                                                yield Ok(chunk);
                                            }
                                        }
                                    } else {
                                        saw_chunk = true;
                                        buffered.push(bytes.clone());
                                        saw_terminal |= if gemini_attempt {
                                            event.as_ref().and_then(request_log::gemini_finish_reason).is_some()
                                        } else {
                                            route_recovery_native_terminal(&bytes, client_wire)
                                        };
                                    }
                                }
                            }
                        }
                        if messages_attempt && started_delivery && attempt_failure.is_some() {
                            recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                            yield Ok(stream::terminal(client_wire, json!({
                                "type":"api_error", "code":"upstream_stream_interrupted",
                                "message":"Upstream Messages stream ended before message_stop"
                            }), None));
                            return;
                        }
                        if attempt_empty {
                            app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &probe_body,
                                    "route_recovery_poll_attempt_empty",
                                    json!({
                                        "poll_attempt": recovery_attempt,
                                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    }),
                                ),
                            );
                        } else if attempt_timeout {
                            let buffered_chunks = buffered.len();
                            let reason = if buffered_chunks > 0 {
                                "stream_idle_timeout"
                            } else {
                                "stream_start_timeout"
                            };
                            app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &probe_body,
                                    "route_recovery_poll_attempt_failed",
                                    json!({
                                        "poll_attempt": recovery_attempt,
                                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                        "exception": {"reason": reason, "buffered_chunks": buffered_chunks},
                                    }),
                                ),
                            );
                            if buffered_chunks == 0 {
                                recovery::clear_route_recovery(
                                    &app.settings,
                                    recovery_state_key.as_deref(),
                                );
                                let error = json!({
                                    "type":"server_error",
                                    "code":"upstream_stream_start_timeout",
                                    "message":format!("{name} produced no response in time, so the stream ended without a terminal response event. Send the message again and it will continue on a working route."),
                                });
                                yield Ok(stream::terminal(client_wire, error, None));
                                return;
                            }
                        } else if let Some((reason, keep_going, chunk_error)) = attempt_failure {
                            if let Some(error) = chunk_error.as_ref() {
                                // The next round publishes this failure. The
                                // original replaces the opening HTTP status
                                // with the error frame's status here; keeping
                                // 503/500 would make the recovery pane name the
                                // rejected request instead of the chunk failure.
                                last_diagnostic_status = error.status.unwrap_or(502);
                                last_diagnostic_text = error.text.clone();
                                last_retry_after = None;
                            }
                            let mut route_excluded = false;
                            if let Some(error) = chunk_error.as_ref() {
                                if streaming_recovery::stream_chunk_error_context_size(error) {
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &probe_body,
                                            "route_recovery_poll_context_size_error",
                                            json!({
                                                "poll_attempt": recovery_attempt,
                                                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                                "exception": streaming_recovery::stream_chunk_error_trace_exception(error),
                                            }),
                                        ),
                                    );
                                    recovery::clear_route_recovery(
                                        &app.settings,
                                        recovery_state_key.as_deref(),
                                    );
                                    let error = json!({
                                        "type":"invalid_request_error",
                                        "code":"context_length_exceeded",
                                        "message": error.text,
                                    });
                                    yield Ok(stream::terminal(client_wire, error, None));
                                    return;
                                }
                                if reasoning_replay::is_encrypted_replay_refused(
                                    error.status.unwrap_or(0),
                                    error.text.as_bytes(),
                                ) && let Some(outcome) =
                                    reasoning_replay::with_encrypted_replay_stripped(&probe_body)
                                {
                                    let dropped_items = outcome.dropped_items;
                                    let repaired_items = outcome.repaired_items;
                                    probe_body = outcome.body;
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &probe_body,
                                            "route_recovery_poll_encrypted_replay_stripped",
                                            json!({
                                                "poll_attempt": recovery_attempt,
                                                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                                "dropped_items": dropped_items,
                                                "repaired_items": repaired_items,
                                                "exception": streaming_recovery::stream_chunk_error_trace_exception(error),
                                            }),
                                        ),
                                    );
                                }
                                if reasoning_replay::is_contract_error(
                                    error.status.unwrap_or(0),
                                    error.text.as_bytes(),
                                ) {
                                    let failed = probe_claims.snapshot().last().cloned();
                                    streaming_recovery::reset_route_exhaustion_retry_state(
                                        &mut probe_body,
                                        failed.as_deref(),
                                        true,
                                        true,
                                        true,
                                    );
                                    let excluded =
                                        crate::responses_request::request_excluded_deployment_ids(
                                            Some(&probe_body),
                                        );
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &probe_body,
                                            "route_recovery_poll_route_excluded",
                                            json!({
                                                "poll_attempt": recovery_attempt,
                                                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                                "excluded_deployment_ids": excluded,
                                                "exception": streaming_recovery::stream_chunk_error_trace_exception(error),
                                            }),
                                        ),
                                    );
                                    route_excluded = true;
                                }
                            }
                            if !route_excluded {
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &probe_body,
                                        "route_recovery_poll_attempt_failed",
                                        json!({
                                            "poll_attempt": recovery_attempt,
                                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                            "exception": {"reason": reason},
                                        }),
                                    ),
                                );
                                if !keep_going {
                                    recovery::clear_route_recovery(
                                        &app.settings,
                                        recovery_state_key.as_deref(),
                                    );
                                    app.activity.record(
                                        "route-trace",
                                        codex_contract::route_trace(
                                            &probe_body,
                                            "route_recovery_poll_terminal_error",
                                            json!({
                                                "poll_attempt": recovery_attempt,
                                                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                                "reason": reason,
                                            }),
                                        ),
                                    );
                                    let error = json!({
                                        "type":"api_error",
                                        "code":"route_recovery_refused",
                                        "message":format!("Recovery attempt failed: {}", reason)
                                    });
                                    yield Ok(stream::terminal(client_wire, error, None));
                                    return;
                                }
                            }
                        } else {
                            recovery::clear_route_recovery(
                                &app.settings,
                                recovery_state_key.as_deref(),
                            );
                            app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &probe_body,
                                    "route_recovery_poll_success",
                                    json!({
                                        "poll_attempt": recovery_attempt,
                                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    }),
                                ),
                            );
                            for chunk in buffered.drain(..) {
                                yield Ok(chunk);
                            }
                            return;
                        }
                        let interval_seconds = if router_cooldown_delay_seconds > 0.0 {
                            std::mem::take(&mut router_cooldown_delay_seconds)
                        } else {
                            poll_interval.as_secs_f64()
                        };
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_next_attempt_scheduled",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "poll_interval_seconds": interval_seconds,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                }),
                            ),
                        );
                        let mut sleeps = Box::pin(
                            streaming_recovery::sleep_route_recovery_poll_interval(
                                interval_seconds,
                                recovery_attempt,
                                client_wire,
                                "interval",
                                false,
                            )
                        );
                        while let Some(chunk) = sleeps.next().await {
                            if let Some(key) = recovery_state_key.as_deref() {
                                recovery::touch_route_recovery(&app.settings, key);
                            }
                            yield Ok(chunk);
                        }
                        continue;
                    }
                    let probe_status = probe.status();
                    let probe_status_code = probe_status.as_u16();
                    last_retry_after = recovery::retry_after_header(probe.headers());
                    let probe_bytes = tokio::time::timeout(
                        Duration::from_secs(5),
                        axum::body::to_bytes(probe.into_body(), 1024 * 1024),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                    let probe_text = String::from_utf8_lossy(&probe_bytes).to_ascii_lowercase();
                    last_diagnostic_status = probe_status_code;
                    last_diagnostic_text = String::from_utf8_lossy(&probe_bytes).into_owned();
                    let mut probe_keep_going = matches!(probe_status_code, 408 | 429)
                        || probe_status.is_server_error()
                        || streaming_recovery::route_recovery_poll_keep_going_for(
                            probe_status_code,
                            &probe_bytes,
                            &app.settings,
                        );
                    if trace_details::context_size_error(&probe_text) {
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_context_size_error",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    "exception": {
                                        "status_code": probe_status_code,
                                        "reason": "context-size-refused",
                                        "message": String::from_utf8_lossy(&probe_bytes),
                                    },
                                }),
                            ),
                        );
                        recovery::clear_route_recovery(
                            &app.settings,
                            recovery_state_key.as_deref(),
                        );
                        let error = json!({
                            "type":"invalid_request_error",
                            "code":"context_length_exceeded",
                            "message": String::from_utf8_lossy(&probe_bytes),
                        });
                        yield Ok(stream::terminal(client_wire, error, None));
                        return;
                    }
                    if reasoning_replay::is_encrypted_replay_refused(
                        probe_status_code,
                        &probe_bytes,
                    ) && let Some(outcome) =
                        reasoning_replay::with_encrypted_replay_stripped(&probe_body)
                    {
                        let dropped_items = outcome.dropped_items;
                        let repaired_items = outcome.repaired_items;
                        probe_body = outcome.body;
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_encrypted_replay_stripped",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    "dropped_items": dropped_items,
                                    "repaired_items": repaired_items,
                                    "exception": {
                                        "status_code": probe_status_code,
                                        "message": String::from_utf8_lossy(&probe_bytes),
                                    },
                                }),
                            ),
                        );
                    }
                    if reasoning_replay::is_contract_error(probe_status_code, &probe_bytes) {
                        let failed = probe_claims.snapshot().last().cloned();
                        streaming_recovery::reset_route_exhaustion_retry_state(
                            &mut probe_body,
                            failed.as_deref(),
                            true,
                            true,
                            true,
                        );
                        let excluded =
                            crate::responses_request::request_excluded_deployment_ids(Some(
                                &probe_body,
                            ));
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_route_excluded",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    "excluded_deployment_ids": excluded,
                                    "exception": {
                                        "status_code": probe_status_code,
                                        "message": String::from_utf8_lossy(&probe_bytes),
                                    },
                                }),
                            ),
                        );
                        probe_keep_going = true;
                    }
                    if !probe_keep_going {
                        recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_terminal_error",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    "status_code": probe_status_code,
                                }),
                            ),
                        );
                        if reasoning_replay::is_encrypted_replay_refused(
                            probe_status_code,
                            &probe_bytes,
                        ) {
                            let error = json!({
                                "type": "server_error",
                                "code": "encrypted_replay_unreadable",
                                "message": reasoning_replay::upstream_encrypted_replay_refused_message(&name),
                            });
                            yield Ok(stream::terminal(client_wire, error, None));
                            return;
                        }
                        if refusal_about_the_body {
                            let (error_type, code, message) =
                                streaming_recovery::refusal_about_the_body_terminal(
                                    &name,
                                    probe_status_code,
                                    &probe_bytes,
                                );
                            let error = json!({
                                "type": error_type,
                                "code": code,
                                "message": message,
                            });
                            yield Ok(stream::terminal(client_wire, error, None));
                            return;
                        }
                        let error = json!({
                            "type":"api_error",
                            "code":"route_recovery_refused",
                            "message":format!("Recovery attempt answered HTTP {}", probe_status_code)
                        });
                        yield Ok(stream::terminal(client_wire, error, None));
                        return;
                    }
                    if channel_refused_single_route
                        && recovery_attempt >= streaming_recovery::CHANNEL_REFUSED_SINGLE_ROUTE_ROUNDS
                    {
                        let mut configured: Vec<String> =
                            routes.iter().map(|route| route.id.clone()).collect();
                        configured.sort();
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_channel_refused_exhausted",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "configured_deployment_ids": configured,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                }),
                            ),
                        );
                        recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                        let error = json!({
                            "type":"server_error",
                            "code":"upstream_route_failure",
                            "message": streaming_recovery::channel_refused_single_route_message(&name),
                        });
                        yield Ok(stream::terminal(client_wire, error, None));
                        return;
                    }
                    if refusal_about_the_body {
                        let mut configured: Vec<String> =
                            routes.iter().map(|route| route.id.clone()).collect();
                        configured.sort();
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_single_route_refused_the_body",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "configured_deployment_ids": configured,
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                }),
                            ),
                        );
                        let (error_type, code, message) =
                            streaming_recovery::refusal_about_the_body_terminal(
                                &name,
                                status.as_u16(),
                                &opening_bytes,
                            );
                        recovery::clear_route_recovery(&app.settings, recovery_state_key.as_deref());
                        let error = json!({
                            "type": error_type,
                            "code": code,
                            "message": message,
                        });
                        yield Ok(stream::terminal(client_wire, error, None));
                        return;
                    }
                    let probe_routes = probe_claims.snapshot();
                    last_probe_order = probe_routes.last().and_then(|id| {
                        routes
                            .iter()
                            .find(|route| route.id == *id)
                            .and_then(|route| route.retry_order)
                    });
                    last_probe_no_deployments =
                        streaming_error_fallback::no_deployments_available_error(&probe_text);
                    if probe_routes
                        .last()
                        .and_then(|id| routes.iter().find(|route| route.id == *id))
                        .is_some_and(|route| route.state.lock().unwrap().network_failure)
                    {
                        network = true;
                        deadline = None;
                    }
                    if cfg.group_deployment_count(&name) == 1
                        && streaming_error_fallback::no_deployments_available_error(&probe_text)
                        && !network
                    {
                        let seconds = streaming_recovery::router_cooldown_seconds(&probe_text);
                        if seconds > 0.0 && !local_timeout {
                            if router_cooldown_waits >= 2 {
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &probe_body,
                                        "route_recovery_poll_router_cooldown_exhausted",
                                        json!({
                                            "poll_attempt": recovery_attempt,
                                            "router_cooldown_waits": router_cooldown_waits,
                                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                        }),
                                    ),
                                );
                                recovery::clear_route_recovery(
                                    &app.settings,
                                    recovery_state_key.as_deref(),
                                );
                                let error = json!({
                                    "type":"api_error",
                                    "code":"route_recovery_timeout",
                                    "message":"The route stayed parked for its stated cooldown"
                                });
                                yield Ok(stream::terminal(client_wire, error, None));
                                return;
                            }
                            router_cooldown_waits += 1;
                            router_cooldown_delay_seconds = seconds.clamp(1.0, 120.0);
                            app.activity.record(
                                "route-trace",
                                codex_contract::route_trace(
                                    &probe_body,
                                    "route_recovery_poll_router_cooldown_wait",
                                    json!({
                                        "poll_attempt": recovery_attempt,
                                        "wait_seconds": router_cooldown_delay_seconds,
                                        "router_cooldown_waits": router_cooldown_waits,
                                        "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    }),
                                ),
                            );
                        } else {
                            single_route_empty_pool_rounds += 1;
                            if single_route_empty_pool_rounds >= 2 {
                                app.activity.record(
                                    "route-trace",
                                    codex_contract::route_trace(
                                        &probe_body,
                                        "route_recovery_poll_single_route_cannot_progress",
                                        json!({
                                            "poll_attempt": recovery_attempt,
                                            "empty_pool_rounds": single_route_empty_pool_rounds,
                                            "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                        }),
                                    ),
                                );
                                recovery::clear_route_recovery(
                                    &app.settings,
                                    recovery_state_key.as_deref(),
                                );
                                let error = json!({
                                    "type":"api_error",
                                    "code":"route_recovery_timeout",
                                    "message":"The single-route group has no remaining candidate"
                                });
                                yield Ok(stream::terminal(client_wire, error, None));
                                return;
                            }
                        }
                    }
                    let excluded_after_attempt =
                        crate::responses_request::request_excluded_deployment_ids(Some(
                            &probe_body,
                        ));
                    if routes.len() == 1
                        && !network
                        && excluded_after_attempt
                            .iter()
                            .any(|id| !excluded_before_attempt.contains(id))
                        && routes
                            .iter()
                            .all(|route| excluded_after_attempt.contains(&route.id))
                        && streaming_error_fallback::no_deployments_available_error(&probe_text)
                    {
                        app.activity.record(
                            "route-trace",
                            codex_contract::route_trace(
                                &probe_body,
                                "route_recovery_poll_single_route_exhausted",
                                json!({
                                    "poll_attempt": recovery_attempt,
                                    "configured_deployment_ids": routes.iter().map(|route| route.id.clone()).collect::<Vec<_>>(),
                                    "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                                    "exception": {"status_code": probe_status_code},
                                }),
                            ),
                        );
                        recovery::clear_route_recovery(
                            &app.settings,
                            recovery_state_key.as_deref(),
                        );
                        let error = json!({
                            "type":"api_error",
                            "code":"route_recovery_timeout",
                            "message":"The single-route group has no remaining candidate"
                        });
                        yield Ok(stream::terminal(client_wire, error, None));
                        return;
                    }
                    let _ = network;
                    let interval_seconds = if router_cooldown_delay_seconds > 0.0 {
                        std::mem::take(&mut router_cooldown_delay_seconds)
                    } else {
                        poll_interval.as_secs_f64()
                    };
                    app.activity.record(
                        "route-trace",
                        codex_contract::route_trace(
                            &probe_body,
                            "route_recovery_poll_next_attempt_scheduled",
                            json!({
                                "poll_attempt": recovery_attempt,
                                "poll_interval_seconds": interval_seconds,
                                "elapsed_seconds": recovery_started.elapsed().as_secs_f64(),
                            }),
                        ),
                    );
                    let mut sleeps = Box::pin(
                        streaming_recovery::sleep_route_recovery_poll_interval(
                            interval_seconds,
                            recovery_attempt,
                            client_wire,
                            "interval",
                            false,
                        )
                    );
                    while let Some(chunk) = sleeps.next().await {
                        if let Some(key) = recovery_state_key.as_deref() {
                            recovery::touch_route_recovery(&app.settings, key);
                        }
                        yield Ok(chunk);
                    }
                }
            };
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache")
                .body(Body::from_stream(body))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
    };
    let mut response = if streaming && !direct && client_wire != Wire::Images {
        stream::deliver(
            timers,
            client_wire,
            announced_response_slot,
            &deliver_model_name,
            dispatch,
        )
        .await
    } else {
        match with_deadline(claude_json_deadline, dispatch).await {
            Ok(response) => response,
            Err(_) => (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"type":"error","error":{
                    "type":"api_error", "code":"messages_response_timeout",
                    "message":"Timed out waiting for a complete Messages response"
                }})),
            )
                .into_response(),
        }
    };
    if response
        .extensions()
        .get::<request_log::AttemptExtension>()
        .is_none()
        && let Some(attempt) = request_log_slot.lock().unwrap().clone()
    {
        response = request_log::attach(response, attempt);
    }
    if !streaming {
        if gemini_client.is_some() {
            response = adapt_gemini_response(response).await;
        }
        if let Some(protocol) = generation_protocol
            && let Some(request) = generation_request.as_ref()
        {
            response = generation_runtime::execute_response(
                response,
                protocol,
                &generation_owned,
                request,
                &generation_followup,
            )
            .await;
        }
    }
    if !streaming && !response.status().is_success() {
        record_codex_fast_tier_result(
            &fast_tier_result_app,
            &fast_tier_result_body,
            None,
            "failure",
            None,
        );
    }
    request_log::finalize_response(response).await
}

fn passthrough_operation(path: &str) -> Option<&str> {
    let operation = path
        .strip_prefix("/v1/")
        .or_else(|| path.strip_prefix('/'))?;
    let mut segments = operation.split('/');
    let resource = segments.next()?;
    if !matches!(resource, "files" | "batches") {
        return None;
    }
    let valid_id = |id: &str| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    };
    match (segments.next(), segments.next(), segments.next()) {
        (None, None, None) => {}
        (Some(id), None, None) if valid_id(id) => {}
        (Some(id), Some(action), None)
            if valid_id(id)
                && matches!(
                    (resource, action),
                    ("files", "content") | ("batches", "cancel")
                ) => {}
        _ => return None,
    }
    Some(operation)
}

async fn search_api_response(operation: &str, request: Request) -> Response {
    if operation == "search/tools" && request.method() == axum::http::Method::GET {
        return Json(json!({"object":"list","data":[]})).into_response();
    }
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), 16 * 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if bytes.is_empty() {
        return internal_server_error_response();
    }
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let parameter = if operation == "search/tools" {
        "query"
    } else {
        "search_tool_name"
    };
    let present = body.get(parameter).is_some_and(|value| {
        value.as_str().is_some_and(|value| !value.trim().is_empty())
            || value.as_array().is_some_and(|values| !values.is_empty())
    });
    if !present {
        return missing_parameter_response("/search", parameter);
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{
            "message":"Search tools are not configured on this router",
            "type":"invalid_request_error",
            "param":Value::Null,
            "code":"400"
        }})),
    )
        .into_response()
}

fn missing_parameter_response(route: &str, parameter: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{
            "message":format!("{route}: Missing required parameter: '{parameter}'."),
            "type":"invalid_request_error",
            "param":parameter,
            "code":"400"
        }})),
    )
        .into_response()
}

fn anthropic_local_error(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "type":"error",
            "error":{
                "type":"invalid_request_error",
                "message":message.into()
            }
        })),
    )
        .into_response()
}

fn empty_json_body_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({
            "error":{
                "message":"Input is a zero-length, empty document: line 1 column 1 (char 0)",
                "type":"internal_server_error",
                "param":Value::Null,
                "code":"500"
            }
        })),
    )
        .into_response()
}

fn internal_server_error_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":{"message":"Internal server error","type":"internal_server_error"}})),
    )
        .into_response()
}

fn json_error_position(bytes: &[u8], offset: usize) -> (usize, usize, usize) {
    let offset = offset.min(bytes.len());
    let prefix = &bytes[..offset];
    let line = prefix.iter().filter(|byte| **byte == b'\n').count() + 1;
    let line_start = prefix
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    (line, offset - line_start + 1, offset)
}

fn json_error_offset(bytes: &[u8], error: &serde_json::Error) -> usize {
    let mut line = 1;
    let mut line_start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if line == error.line() {
            break;
        }
        if *byte == b'\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    line_start.saturating_add(error.column().saturating_sub(1))
}

fn invalid_json_response(operation: &str, bytes: &[u8], error: serde_json::Error) -> Response {
    let raw = error.to_string();
    let serde_offset = json_error_offset(bytes, &error);
    let (detail, offset) = if error.is_eof() {
        ("unexpected end of data".to_owned(), bytes.len())
    } else if raw.starts_with("expected value") {
        (
            "unexpected character, expected a JSON value".to_owned(),
            serde_offset,
        )
    } else if raw.starts_with("expected ident") {
        let mut start = serde_offset.min(bytes.len().saturating_sub(1));
        while start > 0 && bytes[start - 1].is_ascii_alphabetic() {
            start -= 1;
        }
        let expected = match bytes.get(start) {
            Some(b't') => "true",
            Some(b'f') => "false",
            _ => "null",
        };
        (format!("invalid literal, expected '{expected}'"), start)
    } else if raw.starts_with("trailing comma") {
        let comma = bytes[..serde_offset.min(bytes.len())]
            .iter()
            .rposition(|byte| *byte == b',')
            .unwrap_or(serde_offset);
        ("trailing comma is not allowed".to_owned(), comma)
    } else if raw.starts_with("invalid escape") {
        let escape = bytes[..=serde_offset.min(bytes.len().saturating_sub(1))]
            .iter()
            .rposition(|byte| *byte == b'\\')
            .unwrap_or(serde_offset);
        ("invalid escaped sequence in string".to_owned(), escape)
    } else if raw.starts_with("control character") {
        (
            "unexpected control character in string".to_owned(),
            serde_offset,
        )
    } else if raw.starts_with("expected `:`") {
        (
            "unexpected character, expected ':' after key".to_owned(),
            serde_offset,
        )
    } else if raw.starts_with("expected `,` or `}`") {
        (
            "unexpected character, expected ',' or '}'".to_owned(),
            serde_offset,
        )
    } else if raw.starts_with("expected `,` or `]`") {
        (
            "unexpected character, expected ',' or ']'".to_owned(),
            serde_offset,
        )
    } else if raw.starts_with("trailing characters") {
        ("unexpected content after document".to_owned(), serde_offset)
    } else if raw.starts_with("invalid number") {
        let mut start = serde_offset.min(bytes.len().saturating_sub(1));
        while start > 0 && bytes[start - 1].is_ascii_digit() {
            start -= 1;
        }
        if start > 0 && bytes[start - 1] == b'-' {
            start -= 1;
        }
        let leading_zero = bytes.get(start) == Some(&b'0')
            && bytes.get(start + 1).is_some_and(u8::is_ascii_digit)
            || bytes.get(start) == Some(&b'-')
                && bytes.get(start + 1) == Some(&b'0')
                && bytes.get(start + 2).is_some_and(u8::is_ascii_digit);
        if leading_zero {
            ("number with leading zero is not allowed".to_owned(), start)
        } else {
            (raw, start)
        }
    } else {
        (raw, serde_offset)
    };
    let (line, column, character) = json_error_position(bytes, offset);
    let detail = format!("{detail}: line {line} column {column} (char {character})");
    let message = format!("Invalid JSON payload: {detail}");
    if matches!(operation, "messages" | "messages/count_tokens") {
        return anthropic_local_error(message);
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{
            "message":message,
            "type":"invalid_request_error",
            "param":"request_body",
            "code":"400"
        }})),
    )
        .into_response()
}

fn expected_object_response(operation: &str) -> Response {
    let message = "Invalid JSON payload: expected an object";
    if matches!(operation, "messages" | "messages/count_tokens") {
        return anthropic_local_error(message);
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{
            "message":message,
            "type":"invalid_request_error",
            "param":"request_body",
            "code":"400"
        }})),
    )
        .into_response()
}

fn required_route(operation: &str) -> String {
    match operation {
        "images/generations" => "/image/generations".into(),
        _ => format!("/{operation}"),
    }
}

fn json_type_description(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "an integer",
        Value::Number(_) => "a decimal",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn has_default_max_tokens(cfg: &crate::config::Config, body: &Value) -> bool {
    if let Some(user_config) = body.get("user_config") {
        return user_config
            .get("default_litellm_params")
            .and_then(|params| params.get("max_tokens"))
            .is_some_and(|value| !value.is_null());
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    let Some(model) = model else {
        return false;
    };
    if !cfg.doc["router_settings"]["default_litellm_params"]["max_tokens"].is_null() {
        return true;
    }
    cfg.doc["model_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["model_name"].as_str() == Some(model))
        .any(|row| !row["litellm_params"]["max_tokens"].is_null())
}

fn local_json_validation(
    operation: &str,
    body: &Value,
    cfg: &crate::config::Config,
) -> Option<Response> {
    let present = |field: &str| body.get(field).is_some_and(|value| !value.is_null());
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let route = required_route(operation);
    let missing = |field: &str| Some(missing_parameter_response(&route, field));
    match operation {
        "messages" => {
            if body.get("messages").is_none() {
                return Some(anthropic_local_error(
                    "anthropic_messages: Missing required parameter: 'messages'.",
                ));
            }
            if let Some(messages) = body.get("messages")
                && !messages.is_array()
            {
                return Some(anthropic_local_error(format!(
                    "anthropic_messages: Invalid type for 'messages': expected an array, but got {} instead.",
                    json_type_description(messages)
                )));
            }
            // LiteLLM checks key presence for `max_tokens`; an explicit null is
            // accepted here and left for the upstream route to validate.
            if body.get("max_tokens").is_none() && !has_default_max_tokens(cfg, body) {
                return Some(anthropic_local_error(
                    "anthropic_messages: Missing required parameter: 'max_tokens'.",
                ));
            }
        }
        "messages/count_tokens" => {
            if !model {
                return Some(anthropic_local_error("model parameter is required"));
            }
            let messages_present = body["messages"]
                .as_array()
                .is_some_and(|messages| !messages.is_empty());
            if !messages_present {
                return Some(anthropic_local_error("messages parameter is required"));
            }
        }
        "chat/completions" => {
            if !present("messages") {
                return missing("messages");
            }
        }
        "responses" | "responses/compact" => {
            if !present("input") {
                return missing("input");
            }
        }
        "completions" => {
            if !present("prompt") {
                return missing("prompt");
            }
        }
        "embeddings" | "moderations" => {
            if !present("input") {
                return missing("input");
            }
        }
        "rerank" => {
            if !present("query") {
                return missing("query");
            }
            let documents = body
                .get("documents")
                .is_some_and(|value| value.as_array().is_none_or(|values| !values.is_empty()));
            if !documents {
                return missing("documents");
            }
            if !model {
                return missing("model");
            }
        }
        "images/generations" | "videos" => {
            if !present("prompt") && !ephone_media::allows_promptless(cfg, operation, body) {
                return missing("prompt");
            }
        }
        "audio/speech" => {
            if !present("input") {
                return missing("input");
            }
            if !model {
                return missing("model");
            }
        }
        _ => {}
    }
    None
}

fn missing_model_response(operation: &str, messages: bool, model: Option<&str>) -> Response {
    let shown = model.unwrap_or("None");
    if operation == "audio/transcriptions" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{
                "message":format!("{{'error': '/audio/transcriptions: Invalid model name passed in model={shown}. Call `/v1/models` to view available models for your key.'}}"),
                "type":"invalid_request_error",
                "param":Value::Null,
                "code":"400"
            }})),
        )
            .into_response();
    }
    if messages {
        let message = format!(
            "anthropic_messages: Invalid model name passed in model={shown}. Call `/v1/models` to view available models for your key."
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "type":"error",
                "error":{
                    "type":"invalid_request_error",
                    "message":message,
                    "provider_specific_fields":{"error":message}
                }
            })),
        )
            .into_response();
    }
    let route = required_route(operation);
    let text = format!(
        "{route}: Invalid model name passed in model={shown}. Call `/v1/models` to view available models for your key."
    );
    if matches!(operation, "completions" | "rerank" | "images/generations") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{
                "message":format!("400: {{'error': '{text}'}}"),
                "type":"invalid_request_error",
                "param":Value::Null,
                "code":"400"
            }})),
        )
            .into_response();
    }
    if operation == "audio/speech" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail":{"error":text}})),
        )
            .into_response();
    }
    if operation == "moderations" {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":{
                "message":"Missing credentials. Please pass an `api_key`, `workload_identity`, `admin_api_key`, or set the `OPENAI_API_KEY` or `OPENAI_ADMIN_KEY` environment variable.",
                "type":"internal_server_error",
                "param":Value::Null,
                "code":"500"
            }})),
        )
            .into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{
            "message":text,
            "type":"invalid_request_error",
            "param":Value::Null,
            "code":"400",
            "provider_specific_fields":{"error":text}
        }})),
    )
        .into_response()
}

fn approximate_tokens(text: &str) -> u64 {
    if text.trim().is_empty() {
        return 0;
    }
    text.split_whitespace()
        .map(|word| {
            let count = word.chars().count() as u64;
            if word.bytes().all(|byte| byte.is_ascii_digit()) {
                count.div_ceil(3)
            } else {
                count.div_ceil(4)
            }
        })
        .sum::<u64>()
        .max(1)
}

fn content_tokens(content: &Value) -> u64 {
    match content {
        Value::String(text) => approximate_tokens(text),
        Value::Array(parts) => parts
            .iter()
            .map(|part| {
                if let Some(text) = part.as_str() {
                    approximate_tokens(text)
                } else {
                    approximate_tokens(part["text"].as_str().unwrap_or_default())
                        + u64::from(part["image_url"].is_object() || part["source"].is_object())
                        + 3
                }
            })
            .sum(),
        _ => 0,
    }
}

fn local_count_tokens_response(body: &Value) -> Response {
    let messages = body["messages"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut tokens = 3u64;
    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        tokens += 3 + approximate_tokens(role) + content_tokens(&message["content"]);
        if let Some(name) = message["name"].as_str() {
            tokens += approximate_tokens(name) + 1;
        }
    }
    if let Some(system) = body["system"].as_str() {
        tokens += 3 + approximate_tokens(system);
    } else if let Some(system) = body["system"].as_array() {
        tokens += 3 + system.iter().map(content_tokens).sum::<u64>();
    }
    Json(json!({"input_tokens":tokens,"litellm_count_source":"local_estimate"})).into_response()
}

fn missing_form_field_response(field: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail":[{
            "type":"missing",
            "loc":["body",field],
            "msg":"Field required"
        }]})),
    )
        .into_response()
}

fn resource_error_response(status: StatusCode, message: &str, kind: &str, code: &str) -> Response {
    (
        status,
        Json(json!({"error":{
            "message":message,
            "type":kind,
            "param":Value::Null,
            "code":code
        }})),
    )
        .into_response()
}

fn core_ipc_listing_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({
        "protocol_version":1,
        "request_id":"invalid",
        "ok":false,
        "error":{
            "code":code,
            "message":message,
            "retryable":false
        }
    });
    Response::builder()
        .status(status)
        .header(
            axum::http::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )
        .header(axum::http::header::CACHE_CONTROL, "no-store")
        .body(Body::from(body.to_string()))
        .expect("Core IPC listing error response")
}

fn codex_catalog_unavailable(head: bool) -> Response {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(
            axum::http::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )
        .header(axum::http::header::CACHE_CONTROL, "no-store")
        .body(if head {
            Body::empty()
        } else {
            Body::from(
                r#"{"error":{"code":"catalog_unavailable","message":"No exposed model is catalogued yet"}}"#,
            )
        })
        .expect("catalog unavailable response")
}

fn codex_listing_method_not_implemented(method: &axum::http::Method) -> Response {
    if method == axum::http::Method::POST {
        return core_ipc_listing_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Core IPC route is unavailable",
        );
    }
    if method == axum::http::Method::HEAD {
        return Response::builder()
            .status(StatusCode::NOT_IMPLEMENTED)
            .header(axum::http::header::CONTENT_TYPE, "text/html;charset=utf-8")
            .body(Body::empty())
            .expect("HEAD error response");
    }
    let body = format!(
        "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: 501</p>\n        <p>Message: Unsupported method ('{}').</p>\n        <p>Error code explanation: 501 - Server does not support this operation.</p>\n    </body>\n</html>\n",
        method.as_str()
    );
    Response::builder()
        .status(StatusCode::NOT_IMPLEMENTED)
        .header(axum::http::header::CONTENT_TYPE, "text/html;charset=utf-8")
        .body(Body::from(body))
        .expect("unsupported method response")
}

async fn files_upload_validation(
    content_type: &str,
    bytes: Option<&axum::body::Bytes>,
) -> Option<Response> {
    if !content_type.starts_with("multipart/form-data") {
        return Some(missing_form_field_response("purpose"));
    }
    let Some(bytes) = bytes else {
        return Some(missing_form_field_response("purpose"));
    };
    if let Ok((has_purpose, has_file)) =
        crate::media::multipart_field_presence(content_type, bytes.clone()).await
    {
        if !has_purpose {
            return Some(missing_form_field_response("purpose"));
        }
        if !has_file {
            return Some(missing_form_field_response("file"));
        }
    }
    None
}

async fn resource_unavailable_response(
    operation: &str,
    method: &str,
    params: &[(String, String)],
    content_type: &str,
    multipart: Option<&axum::body::Bytes>,
) -> Response {
    if operation == "batches" || operation.starts_with("batches/") {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":{
                "message":"Internal server error",
                "type":"internal_server_error"
            }})),
        )
            .into_response();
    }
    let parts = operation.split('/').collect::<Vec<_>>();
    if parts.first() != Some(&"files") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if parts.len() == 1 {
        if method == "POST" {
            if let Some(response) = files_upload_validation(content_type, multipart).await {
                return response;
            }
            return resource_error_response(
                StatusCode::NOT_FOUND,
                "Error code: 404",
                "invalid_request_error",
                "404",
            );
        }
        if let Some((_, raw)) = params.iter().find(|(name, _)| name == "limit") {
            if let Ok(limit) = raw.parse::<i64>() {
                if limit < 1 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{
                            "message":format!("Invalid 'limit': integer below minimum value. Expected a value >= 1, but got {limit} instead."),
                            "type":"invalid_request_error",
                            "param":"limit",
                            "code":"400"
                        }})),
                    )
                        .into_response();
                }
                if limit > 10_000 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{
                            "message":format!("Invalid 'limit': integer above maximum value. Expected a value <= 10000, but got {limit} instead."),
                            "type":"invalid_request_error",
                            "param":"limit",
                            "code":"400"
                        }})),
                    )
                        .into_response();
                }
            }
        }
        return resource_error_response(
            StatusCode::NOT_FOUND,
            "Error code: 404",
            "invalid_request_error",
            "404",
        );
    }
    if method == "DELETE" && parts.len() == 2 {
        return resource_error_response(
            StatusCode::NOT_FOUND,
            "Error code: 404 - Files API is not enabled",
            "not_found_error",
            "404",
        );
    }
    resource_error_response(
        StatusCode::NOT_FOUND,
        "Error code: 404",
        "invalid_request_error",
        "404",
    )
}

async fn passthrough_resource(
    app: &Shared,
    cfg: &crate::config::Config,
    headers: &HeaderMap,
    request: Request,
    operation: &str,
) -> Response {
    let method = request.method().clone();
    let parts = operation.split('/').collect::<Vec<_>>();
    let (allowed, allow) = passthrough_method_rule(operation, &method);
    if !allowed {
        return method_not_allowed(allow);
    }
    let Ok(mut params) = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(request.uri())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut models = params
        .iter()
        .filter(|(name, _)| name == "model")
        .map(|(_, v)| v.as_str());
    let selected = match models.next() {
        Some(alias) => match cfg.resolve(alias) {
            Some(name) if models.next().is_none() => Some(name),
            _ => return (StatusCode::BAD_REQUEST, "Invalid resource model").into_response(),
        },
        None => None,
    };
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let mut body = request.into_body();
    let mut upload = None;
    let mut batch_route = None;
    let mut files_multipart = None;
    if operation == "files" && method == "POST" && content_type.starts_with("multipart/form-data") {
        let bytes = match axum::body::to_bytes(body, 200 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        };
        files_multipart = Some(bytes.clone());
        match crate::media::batch_form(content_type, bytes.clone(), &app.resources, cfg, selected)
            .await
        {
            Ok(Some((route, form))) => {
                batch_route = Some(route);
                upload = Some(form);
                body = Body::empty();
            }
            Ok(None) => body = Body::from(bytes),
            Err(_) => {
                if let Some(response) =
                    files_upload_validation(content_type, files_multipart.as_ref()).await
                {
                    return response;
                }
                return (StatusCode::BAD_REQUEST,Json(json!({"error":{"type":"invalid_request_error","message":"Invalid batch file or ambiguous model deployment"}}))).into_response();
            }
        }
    }
    let kind = parts[0];
    let local = parts.get(1).copied().unwrap_or_default();
    let mut binding = match app.resources.lookup(kind, local) {
        Ok(v) => v,
        Err(()) => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut path = operation.to_owned();
    if let Some(entry) = &binding {
        path = operation.replacen(local, &entry.upstream, 1);
    }
    for (_, value) in params
        .iter_mut()
        .filter(|(name, _)| matches!(name.as_str(), "after" | "before"))
    {
        match app.resources.lookup(kind, value) {
            Ok(Some(cursor)) => {
                if binding.is_some() {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                *value = cursor.upstream.clone();
                binding = Some(cursor);
            }
            Ok(None) => (),
            Err(()) => return StatusCode::NOT_FOUND.into_response(),
        }
    }
    if operation == "batches" && method == "POST" && content_type.starts_with("application/json") {
        let Ok(bytes) = axum::body::to_bytes(body, 16 * 1024 * 1024).await else {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        if bytes.is_empty() {
            return internal_server_error_response();
        }
        let mut data = match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(data)) => Value::Object(data),
            Ok(_) => return expected_object_response("batches"),
            Err(error) => return invalid_json_response("batches", &bytes, error),
        };
        if let Some(id) = data["input_file_id"].as_str() {
            match app.resources.lookup("files", id) {
                Ok(Some(entry)) => {
                    data["input_file_id"] = entry.upstream.clone().into();
                    binding = Some(entry);
                    body = Body::from(data.to_string());
                }
                Ok(None) => body = Body::from(bytes),
                Err(()) => return StatusCode::NOT_FOUND.into_response(),
            }
        } else {
            body = Body::from(bytes);
        }
    }
    let operation = path.as_str();
    let mut routes = cfg.routes.iter().filter(|r| {
        batch_route.is_none_or(|chosen| chosen.id == r.id)
            && binding.as_ref().is_none_or(|entry| entry.matches(r))
            && selected.is_none_or(|name| r.name == name)
            && !r.realtime()
            && !r.image()
            && !r.audio
            && r.wire != Wire::Messages
    });
    let Some(route) = routes.next() else {
        if binding.is_some() {
            return StatusCode::NOT_FOUND.into_response();
        }
        return resource_unavailable_response(
            operation,
            method.as_str(),
            &params,
            content_type,
            files_multipart.as_ref(),
        )
        .await;
    };
    let endpoint = wire::endpoint_for(&route.base, operation);
    if routes.any(|r| r.key != route.key || wire::endpoint_for(&r.base, operation) != endpoint) {
        if selected.is_none() && binding.is_none() && batch_route.is_none() {
            return resource_unavailable_response(
                operation,
                method.as_str(),
                &params,
                content_type,
                files_multipart.as_ref(),
            )
            .await;
        }
        return (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"Select a model with one upstream account using ?model=", "type":"invalid_request_error"}}))).into_response();
    }
    let managed = binding.is_some()
        || app.resources.manages(route)
        || cfg.routes.iter().any(|r| {
            !r.realtime()
                && !r.image()
                && !r.audio
                && r.wire != Wire::Messages
                && (r.key != route.key || wire::endpoint_for(&r.base, operation) != endpoint)
        });
    let mut url = match reqwest::Url::parse(&endpoint) {
        Ok(v) => v,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    for (name, value) in params.iter().filter(|(name, _)| name != "model") {
        url.query_pairs_mut().append_pair(name, value);
    }
    let Some(permit) = route.slots.try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let mut builder = app
        .client
        .request(method.clone(), url)
        .timeout(Duration::from_secs(180));
    let rebuilt = upload.is_some();
    if let Some(form) = upload {
        builder = builder.multipart(form);
    } else if method == "POST" {
        builder = builder.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }
    for name in [
        "accept",
        "content-type",
        "range",
        "openai-beta",
        "idempotency-key",
        "if-none-match",
        "if-modified-since",
    ] {
        if rebuilt && name == "content-type" {
            continue;
        }
        if let Some(value) = headers.get(name) {
            builder = builder.header(name, value)
        }
    }
    let Some((route_key, account_id)) = upstream_key(app, route).await else {
        return (
            StatusCode::UNAUTHORIZED,
            "Provider account is signed out or expired",
        )
            .into_response();
    };
    if !route_key.is_empty() {
        builder = builder.bearer_auth(&route_key);
    }
    if let Some(account_id) = account_id {
        builder = builder.header("ChatGPT-Account-Id", account_id);
    }
    let response = match builder.send().await {
        Ok(response) => response,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let status = response.status();
    let upstream_headers = response.headers().clone();
    let rewrite = managed
        && status.is_success()
        && status != StatusCode::NO_CONTENT
        && !operation.ends_with("/content");
    let mut output = Response::builder().status(status);
    for (key, value) in &upstream_headers {
        if rewrite
            && matches!(
                key.as_str(),
                "etag" | "content-encoding" | "content-md5" | "location"
            )
        {
            continue;
        }
        if matches!(
            key.as_str(),
            "set-cookie" | "transfer-encoding" | "content-length" | "connection" | "keep-alive"
        ) {
            continue;
        }
        output = output.header(key, value);
    }
    if rewrite {
        let Ok(mut data) = response.json::<Value>().await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        if app.resources.rewrite(route, kind, &mut data).is_err() {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        if method == "DELETE" && app.resources.forget(local).is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        return output.body(Body::from(data.to_string())).unwrap();
    }
    if method == "DELETE" && status.is_success() && app.resources.forget(local).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    output
        .body(Body::from_stream(response.bytes_stream().map(
            move |chunk| {
                let _held = &permit;
                chunk
            },
        )))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}
// Keep transport bytes intact while recognizing complete protocol events.
fn native_terminal(frame: &[u8], wire: crate::wire::Wire, id: &mut Option<String>) -> bool {
    use crate::wire::Wire;
    let Ok(frame) = std::str::from_utf8(frame) else {
        return false;
    };
    let mut event = "";
    let mut data = String::new();
    for line in frame.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim();
        }
        if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.trim());
        }
    }
    if data.is_empty() {
        return false;
    }
    if data == "[DONE]" {
        return true;
    }
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(&data) else {
        return false;
    };
    if wire == Wire::Responses && id.is_none() {
        *id = payload["response"]["id"]
            .as_str()
            .or_else(|| payload["response_id"].as_str())
            .map(str::to_owned);
    }
    let kind = payload["type"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(event);
    if kind == "error" || !payload["error"].is_null() {
        return true;
    }
    match wire {
        Wire::Responses => {
            matches!(
                kind,
                "response.completed"
                    | "response.incomplete"
                    | "response.failed"
                    | "response.cancelled"
            ) || responses_terminal::is_completed_event(&payload)
                || responses_terminal::is_incomplete_terminal(&payload)
                || (kind == "response"
                    && payload["response"]["status"]
                        .as_str()
                        .is_some_and(|status| status.eq_ignore_ascii_case("completed")))
        }
        Wire::Messages => kind == "message_stop",
        _ => false,
    }
}
/// The native (Chat / Anthropic Messages) reading of the original
/// _native_stream_chunk_is_terminal for a route-recovery poll attempt.
fn route_recovery_native_terminal(frame: &[u8], wire: Wire) -> bool {
    match wire {
        Wire::Messages => {
            let mut id = None;
            native_terminal(frame, wire, &mut id)
        }
        Wire::Chat => {
            chat_payload(frame).is_some_and(|payload| {
                payload["choices"].as_array().is_some_and(|choices| {
                    choices
                        .iter()
                        .any(|choice| !choice["finish_reason"].is_null())
                })
            }) || raw_sse_is_done(frame)
        }
        _ => false,
    }
}

fn sse_separator(bytes: &[u8]) -> Option<(usize, usize)> {
    let lf = bytes.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2));
    let crlf = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| (p, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, None) => a,
        (None, b) => b,
    }
}
fn listing(
    cfg: &crate::config::Config,
    path: &str,
    method: &axum::http::Method,
    headers: &HeaderMap,
    peer: std::net::IpAddr,
    query_and_filter: (&str, bool),
    home: &std::path::Path,
) -> Option<Response> {
    let (query, hide_generation) = query_and_filter;
    let selector = path.starts_with("/api/model_selector/");
    let supported =
        path == "/v1/models" || path == "/models" || path == "/codex/models" || selector;
    if !supported {
        return None;
    }
    if method != axum::http::Method::GET && !(method == axum::http::Method::HEAD && !selector) {
        if path == "/codex/models" {
            return Some(codex_listing_method_not_implemented(method));
        }
        return Some(method_not_allowed("GET"));
    }
    let keyless_allowed = local_listing_key::allows_keyless_listing(&method, &path, peer, &headers);
    let has_credential = has_auth_credential(&headers);
    if (has_credential && !authorized(cfg, &auth_value(headers)))
        || (!has_credential && (!keyless_allowed || selector))
    {
        if path == "/codex/models" {
            return Some(core_ipc_listing_error(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Core IPC authentication failed",
            ));
        }
        return Some(auth_error_response(headers));
    }
    if selector
        && !matches!(
            path,
            "/api/model_selector/cc" | "/api/model_selector/ccd" | "/api/model_selector/ccr"
        )
    {
        return Some((StatusCode::NOT_FOUND, Json(json!({"detail":"Not Found"}))).into_response());
    }
    let params = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(
        &format!("/{query}").parse().ok()?,
    )
    .ok()?
    .0;
    let generic = matches!(path, "/models" | "/v1/models");
    let codex =
        path == "/codex/models" || generic && params.iter().any(|(key, _)| key == "client_version");
    let antigravity = generic
        && !codex
        && params
            .iter()
            .any(|(k, v)| k == "format" && v.eq_ignore_ascii_case("antigravity"));
    let claude_desktop = generic && !codex && claude_desktop_client(headers);
    let claude_code = generic && !codex && !claude_desktop && claude_code_client(headers);
    let anthropic =
        path.starts_with("/api/model_selector/") || headers.contains_key("anthropic-version");
    let codex_client_version = if path == "/codex/models" {
        params.iter().find_map(|(key, value)| {
            let version = value.trim();
            (key == "client_version" && !version.is_empty()).then_some(version)
        })
    } else {
        None
    };
    let installed_native =
        path == "/codex/models" && crate::native_codex_catalog::cached().is_empty();
    if installed_native
        && crate::native_codex_catalog::catalog_carries_native_profile(
            &crate::activity::codex_home(home).join("model-catalog.json"),
        )
    {
        return Some(codex_catalog_unavailable(
            method == axum::http::Method::HEAD,
        ));
    }
    let codex_release = if installed_native {
        codex_client_version
            .map(crate::native_codex_catalog::load_release_catalog)
            .filter(|models| !models.is_empty())
    } else {
        None
    };
    let mut result = if antigravity {
        cfg.listing_base(path, anthropic)
    } else if let Some(native) = codex_release.as_deref() {
        cfg.listing_codex_release(path, native)
    } else if generic && codex && params.iter().any(|(key, _)| key == "client_version") {
        cfg.listing_versioned_codex(path)
    } else {
        cfg.listing(path, codex, anthropic)
    };
    if generic
        && codex
        && let Some((_, version)) = params.iter().find(|(k, _)| k == "client_version")
        && let Some((major, minor)) = version.split_once('.')
        && major == "0"
        && minor
            .split('.')
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v < 154)
    {
        for row in result["models"].as_array_mut().into_iter().flatten() {
            if let Some(levels) = row
                .get_mut("supported_reasoning_levels")
                .and_then(Value::as_array_mut)
            {
                levels.retain(|v| v["effort"] != "persistent");
            }
            let mut remove_messages = false;
            if let Some(m) = row.get_mut("model_messages").and_then(Value::as_object_mut) {
                m.remove("persistent_turn_budget");
                remove_messages = m.is_empty();
            }
            if remove_messages && let Some(object) = row.as_object_mut() {
                object.remove("model_messages");
            }
        }
    }
    if anthropic && (claude_desktop || claude_code) {
        let unknown_window = cfg.unknown_context_window();
        let mut shaped = Vec::new();
        for row in result["data"].as_array().into_iter().flatten() {
            if hide_generation && row_is_generation(row) {
                continue;
            }
            let public = row["id"].as_str().unwrap_or_default().to_owned();
            let window = row["max_input_tokens"].as_u64();
            let (computed, _) = crate::catalog::claude_picker(&public, window);
            let alias = row["claude_alias"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or(computed);
            if claude_desktop {
                let mut model = json!({
                    "type": "model",
                    "id": alias,
                    "display_name": row["display_name"].as_str().unwrap_or(&public),
                    "created_at": row["created_at"],
                    "max_input_tokens": window,
                    "max_tokens": row["max_tokens"]
                });
                // Desktop otherwise uses the long Mythos subtitle for our generated aliases.
                // Keep those IDs so existing sessions and Claude Code's modelSettings still match.
                if row["behaves_as"].is_string() {
                    if let Some(tokens) = window {
                        let description = if tokens >= 1_000_000 && tokens % 1_000_000 == 0 {
                            format!("{}M context", tokens / 1_000_000)
                        } else if tokens >= 1_000 && tokens % 1_000 == 0 {
                            format!("{}K context", tokens / 1_000)
                        } else {
                            format!("{tokens} tokens")
                        };
                        model["description"] = description.into();
                    }
                }
                shaped.push(model);
            } else {
                let id = claude_code_listed_id(&public, window);
                shaped.push(json!({
                    "type": "model",
                    "id": id,
                    "source_model": public,
                    "display_name": row["display_name"].as_str().unwrap_or(&public),
                    "created_at": row["created_at"],
                    "max_input_tokens": window.unwrap_or(unknown_window),
                    "max_tokens": row["max_tokens"]
                }));
            }
        }
        if claude_desktop {
            shaped.sort_by_key(|row| {
                row["display_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
            });
        }
        result["data"] = Value::Array(shaped);
        result["first_id"] = result["data"]
            .as_array()
            .and_then(|rows| rows.first())
            .and_then(|row| row["id"].as_str())
            .map(Value::from)
            .unwrap_or(Value::Null);
        result["last_id"] = result["data"]
            .as_array()
            .and_then(|rows| rows.last())
            .and_then(|row| row["id"].as_str())
            .map(Value::from)
            .unwrap_or(Value::Null);
    }
    if hide_generation && agent_client(headers) {
        let generation_only = cfg
            .routes
            .iter()
            .filter(|route| {
                (route.image() || route.audio)
                    && !cfg
                        .routes
                        .iter()
                        .any(|other| other.name == route.name && !other.image() && !other.audio)
            })
            .map(|route| route.name.as_str())
            .collect::<std::collections::HashSet<_>>();
        let is_generator = |row: &Value| {
            if row["conversation"] == false
                || row["mode"].as_str().is_some_and(|mode| {
                    let mode = mode.to_ascii_lowercase();
                    mode.contains("image")
                        || mode.contains("video")
                        || mode.contains("audio_generation")
                })
                || row["type"].as_str().is_some_and(|kind| {
                    matches!(kind.to_ascii_lowercase().as_str(), "image" | "video")
                })
            {
                return true;
            }
            ["id", "slug", "modelId", "model_id", "name"]
                .iter()
                .filter_map(|key| row.get(key).and_then(Value::as_str))
                .any(|name| {
                    let base = name.rsplit_once(':').map_or(name, |(base, _)| base);
                    generation_only.contains(base)
                })
        };
        for key in ["data", "models", "list"] {
            if let Some(rows) = result.get_mut(key).and_then(Value::as_array_mut) {
                rows.retain(|row| !is_generator(row));
            }
        }
        if result["data"].is_array() && result.get("first_id").is_some() {
            result["first_id"] = result["data"]
                .as_array()
                .and_then(|rows| rows.first())
                .and_then(|row| row["id"].as_str())
                .map(Value::from)
                .unwrap_or(Value::Null);
            result["last_id"] = result["data"]
                .as_array()
                .and_then(|rows| rows.last())
                .and_then(|row| row["id"].as_str())
                .map(Value::from)
                .unwrap_or(Value::Null);
        }
        if let Some(surfaces) = result
            .get_mut("model_selector_config")
            .and_then(Value::as_array_mut)
        {
            for surface in surfaces {
                if let Some(rows) = surface.get_mut("models").and_then(Value::as_array_mut) {
                    rows.retain(|row| !is_generator(row));
                }
            }
        }
    }
    if antigravity {
        result = cfg.antigravity_listing(&result, home, hide_generation);
    }
    let mut response = if path == "/codex/models" {
        let body = if codex_client_version.is_some() {
            serde_json::to_string(&result).expect("catalog serializes")
        } else {
            let mut body = serde_json::to_string_pretty(&result).expect("catalog serializes");
            body.push('\n');
            body
        };
        Response::builder()
            .status(StatusCode::OK)
            .header(
                axum::http::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )
            .header(axum::http::header::CACHE_CONTROL, "no-store")
            .body(Body::from(body))
            .expect("catalog response")
    } else {
        Json(result).into_response()
    };
    if method == "HEAD" {
        *response.body_mut() = Body::empty()
    }
    Some(response)
}

fn agent_client(headers: &HeaderMap) -> bool {
    if ["x-gateway-client", "x-young-router-client"]
        .iter()
        .any(|key| {
            headers
                .get(*key)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| !value.trim().is_empty())
        })
    {
        return true;
    }
    let originator = headers
        .get("originator")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if originator.contains("codex") {
        return true;
    }
    let agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    crate::agent_clients::matches_user_agent(agent)
}

pub(super) fn browser_user_agent() -> &'static str {
    if cfg!(target_os = "windows") {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36 Edg/141.0.0.0"
    } else {
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.6 Safari/605.1.15"
    }
}

fn is_self_identifying_user_agent(value: &str) -> bool {
    let raw = value.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return false;
    }
    let decoded = percent_encoding::percent_decode_str(&raw)
        .decode_utf8_lossy()
        .to_ascii_lowercase();
    [
        "young router",
        "young-router",
        "youngrouter",
        "young_router",
    ]
    .iter()
    .any(|marker| raw.contains(marker) || decoded.contains(marker))
}

fn claude_desktop_client(headers: &HeaderMap) -> bool {
    if headers
        .get("x-young-router-client")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("claude-desktop"))
    {
        return true;
    }
    if headers
        .get("anthropic-version")
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| value.trim().is_empty())
    {
        return false;
    }
    let agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    agent.contains("electron/")
        && !agent.starts_with("claude-code/")
        && !agent.starts_with("claude-cli/")
}

fn claude_code_client(headers: &HeaderMap) -> bool {
    if headers
        .get("x-gateway-client")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("claude-code"))
    {
        return true;
    }
    let agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    agent.starts_with("claude-code/") || agent.starts_with("claude-cli/")
}

fn row_is_generation(row: &Value) -> bool {
    row["mode"].as_str().is_some_and(|mode| {
        let mode = mode.to_ascii_lowercase();
        mode.contains("image") || mode.contains("video") || mode.contains("audio_generation")
    }) || matches!(row["type"].as_str(), Some("image" | "video"))
}

fn claude_code_listed_id(name: &str, window: Option<u64>) -> String {
    let mut id = if name.to_ascii_lowercase().contains("claude") {
        name.to_owned()
    } else {
        let mut alias = String::from("claude-router-");
        for byte in name.as_bytes() {
            use std::fmt::Write as _;
            write!(&mut alias, "{byte:02x}").expect("hex formatting");
        }
        alias
    };
    if window.is_some_and(|window| window >= 1_000_000)
        && !id.to_ascii_lowercase().ends_with("[1m]")
    {
        id.push_str("[1m]");
    }
    id
}

const WIRE_TAILS: &[&str] = &["messages", "messages/count_tokens"];

fn canonical_path(path: &str) -> bool {
    matches!(
        path,
        "/v1/models"
            | "/models"
            | "/codex/models"
            | "/chat/completions"
            | "/v1/chat/completions"
            | "/completions"
            | "/v1/completions"
            | "/responses"
            | "/v1/responses"
            | "/responses/compact"
            | "/v1/responses/compact"
            | "/v1/messages"
            | "/v1/messages/count_tokens"
            | "/embeddings"
            | "/v1/embeddings"
            | "/moderations"
            | "/v1/moderations"
            | "/rerank"
            | "/v1/rerank"
            | "/images/generations"
            | "/v1/images/generations"
            | "/images/edits"
            | "/v1/images/edits"
            | "/audio/speech"
            | "/v1/audio/speech"
            | "/audio/transcriptions"
            | "/v1/audio/transcriptions"
            | "/videos"
            | "/v1/videos"
            | "/v1/alpha/search"
            | "/alpha/search"
            | "/search"
            | "/v1/search"
            | "/search/tools"
            | "/v1/search/tools"
            | "/api/event_logging/batch"
    ) || path.starts_with("/api/model_selector/")
        || canonical_dynamic_resource_path(path)
        || audio_generation::canonical_path(path)
        || gemini_adapter::parse_path(path).is_some()
}

fn canonical_dynamic_resource_path(path: &str) -> bool {
    if let Some(tail) = path.strip_prefix("/v1/threads/") {
        return single_resource_segment(tail)
            || tail
                .strip_suffix("/messages")
                .is_some_and(single_resource_segment)
            || tail
                .strip_suffix("/runs")
                .is_some_and(single_resource_segment);
    }
    [
        "/v1/vector_stores/",
        "/v1/containers/",
        "/v1/skills/",
        "/v1/evals/",
        "/v1/workflows/runs/",
    ]
    .iter()
    .any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(single_resource_segment)
    })
}

fn single_resource_segment(value: &str) -> bool {
    !value.is_empty() && !value.contains('/')
}

pub(crate) fn auth_failure_message(headers: &HeaderMap) -> &'static str {
    auth_failure_message_with_fallback_key(headers, None)
}

fn auth_failure_message_with_fallback_key(
    headers: &HeaderMap,
    fallback_key: Option<&str>,
) -> &'static str {
    const INVALID: &str = "Authentication Error, Invalid proxy server token passed. The key does not match the master key, and no database is configured to look up virtual keys. Set DATABASE_URL to use virtual keys.";
    const MALFORMED: &str =
        "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix.";
    const MISSING: &str = "Authentication Error, No api key passed in.";

    if let Some(token) = auth_token_from_headers(headers) {
        return if token.is_empty() { MALFORMED } else { INVALID };
    }
    if fallback_key.is_some_and(|key| !key.is_empty()) {
        INVALID
    } else {
        MISSING
    }
}

fn record_pre_route_request_failure(app: &Shared, path: &str, reason: &str) {
    app.activity.record(
        "requests",
        json!({
            "path": path,
            "stream": false,
            "status": "failure",
            "error": {"reason": reason}
        }),
    );
}

fn auth_error_response(headers: &HeaderMap) -> Response {
    auth_error_response_with_google_key(headers, None)
}

fn auth_error_response_with_google_key(
    headers: &HeaderMap,
    fallback_key: Option<&str>,
) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": {
                "message": auth_failure_message_with_fallback_key(headers, fallback_key),
                "type": "auth_error",
                "param": Value::Null,
                "code": "401"
            }
        })),
    )
        .into_response()
}

fn anthropic_auth_error_response(headers: &HeaderMap) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "type": "error",
            "error": {
                "type": "authentication_error",
                "message": auth_failure_message(headers),
                "litellm_error_type": "auth_error"
            }
        })),
    )
        .into_response()
}

fn method_not_allowed(allow: &'static str) -> Response {
    let mut response = Json(json!({"detail":"Method Not Allowed"})).into_response();
    *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    response.headers_mut().insert(
        axum::http::header::ALLOW,
        axum::http::HeaderValue::from_static(allow),
    );
    response
}

fn anthropic_method_not_allowed() -> Response {
    let mut response = (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "Method Not Allowed"
            }
        })),
    )
        .into_response();
    response.headers_mut().insert(
        axum::http::header::ALLOW,
        axum::http::HeaderValue::from_static("POST"),
    );
    response
}

fn passthrough_method_rule(operation: &str, method: &axum::http::Method) -> (bool, &'static str) {
    match operation.split('/').collect::<Vec<_>>().as_slice() {
        ["files" | "batches"] => (matches!(method.as_str(), "GET" | "POST"), "POST"),
        ["files", _] => (matches!(method.as_str(), "GET" | "DELETE"), "GET"),
        ["files", _, "content"] => (matches!(method.as_str(), "GET" | "DELETE"), "GET"),
        ["batches", _] => (method == "GET", "GET"),
        ["batches", _, "cancel"] => (matches!(method.as_str(), "GET" | "POST"), "GET"),
        _ => (false, "GET"),
    }
}

fn is_protected_discovery_path(path: &str) -> bool {
    matches!(
        path,
        "/health/latest" | "/model/info" | "/v1/model/info" | "/model_group/info"
    ) || path
        .strip_prefix("/v1/models/")
        .or_else(|| path.strip_prefix("/models/"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

fn protected_discovery(
    cfg: &crate::config::Config,
    method: &axum::http::Method,
    path: &str,
) -> Option<Response> {
    if *method != axum::http::Method::GET {
        return Some(method_not_allowed("GET"));
    }
    if path == "/health/latest" {
        let mut response =
            Json(json!({"detail":{"error":"Database not initialized"}})).into_response();
        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        return Some(response);
    }
    let id = path
        .strip_prefix("/v1/models/")
        .or_else(|| path.strip_prefix("/models/"))?;
    let listing = cfg.listing("/v1/models", false, false);
    if let Some(row) = listing["data"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == id))
    {
        return Some(Json(row.clone()).into_response());
    }
    Some(
        (
            StatusCode::NOT_FOUND,
            Json(json!({
                "detail": format!("The model `{id}` does not exist or is not accessible")
            })),
        )
            .into_response(),
    )
}

fn route_miss(method: &axum::http::Method, path: &str) -> Option<Response> {
    let doubled = path == "/v1/v1" || path.starts_with("/v1/v1/");
    let bare = !path.starts_with("/v1") && WIRE_TAILS.contains(&path.trim_matches('/'));
    (doubled || bare).then(|| {
        let method = method.as_str();
        let message = if doubled {
            let meant = &path["/v1".len()..];
            let messages = meant
                .trim_start_matches("/v1/")
                .trim_start_matches('/')
                .split('/')
                .next()
                == Some("messages");
            let advice = if messages {
                "this client's base URL must be this host's origin with no /v1, because the messages wire adds the prefix itself"
            } else {
                "this client's base URL ends in /v1 one time too many: it should end with exactly one /v1, because this wire appends only the endpoint"
            };
            format!(
                "This gateway has no route for {method} {path}; the path it meant is {method} {meant}. The /v1 prefix arrived twice, so {advice}. Nothing was sent to a provider."
            )
        } else {
            format!(
                "This gateway has no route for {method} {path}; the path it meant is {method} /v1{path}. That path is served here, so this client's base URL is missing the /v1 suffix instead. Nothing was sent to a provider."
            )
        };
        miss_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            if doubled {
                "api_prefix_doubled"
            } else {
                "api_prefix_missing"
            },
            message,
        )
    })
}

fn unknown_route(method: &axum::http::Method, path: &str) -> Response {
    miss_response(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "unknown_route",
        format!(
            "This gateway has no route for {} {path}. Check the endpoint and the base URL this client is configured with. Nothing was sent to a provider.",
            method.as_str()
        ),
    )
}

fn miss_response(
    status: StatusCode,
    kind: &str,
    code: &str,
    message: impl Into<String>,
) -> Response {
    let mut response = Json(json!({
        "type": "error",
        "error": {
            "type": kind,
            "message": message.into(),
            "param": Value::Null,
            "code": code
        }
    }))
    .into_response();
    *response.status_mut() = status;
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

fn record_reasoning_feedback(
    app: &crate::Shared,
    session: Option<&str>,
    model: &str,
    deployment: &str,
    route_key: &Value,
    replayed: &[String],
    response: &Value,
    trace_context: &Value,
) {
    let rejected = crate::affinity::rejected_ids(replayed, response);
    if rejected.is_empty() {
        return;
    }
    app.affinity.record(
        &app.settings,
        session,
        model,
        deployment,
        route_key.as_str().unwrap_or(deployment),
        &rejected,
    );
    app.activity.record(
        "route-trace",
        codex_contract::route_trace_from_context(
            trace_context,
            "responses_reasoning_rejected",
            json!({"deployment_id":deployment,"route_key":route_key,"count":rejected.len()}),
        ),
    );
}

pub fn authorized(cfg: &crate::config::Config, k: &str) -> bool {
    !k.is_empty() && k.as_bytes().ct_eq(cfg.key.as_bytes()).into()
}
pub fn auth_value(h: &HeaderMap) -> String {
    auth_token_from_headers(h).unwrap_or_default()
}

fn bearer_credential(value: &str) -> Option<&str> {
    let (scheme, credential) = value.split_once(' ')?;
    let token = credential.trim();
    ((scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("dpop"))
        && !token.is_empty())
    .then_some(token)
}

fn aws_credential_token(value: &str) -> Option<String> {
    if !value.starts_with("AWS4-HMAC-SHA256") {
        return None;
    }
    // `re.search(r"Credential=Bearer\s+([^/\s,]+)")` then fall back to
    // `Credential=...`: any run of whitespace after `Bearer` is accepted.
    let bearer = value
        .split_once("Credential=Bearer")
        .map(|(_, tail)| {
            if tail
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_whitespace())
            {
                tail.trim_start_matches(|ch: char| ch.is_ascii_whitespace())
            } else {
                ""
            }
        })
        .filter(|tail| tail.len() > 0 && !tail.starts_with(['/', ',']));
    let credential = bearer.or_else(|| value.split_once("Credential=").map(|(_, tail)| tail))?;
    let end = credential
        .find(|ch: char| ch == '/' || ch.is_whitespace() || ch == ',')
        .unwrap_or(credential.len());
    Some(credential[..end].to_owned())
}

fn litellm_header_token(value: &str) -> String {
    for prefix in ["Bearer ", "Basic ", "bearer "] {
        if value.starts_with(prefix) {
            return value.replace(prefix, "");
        }
    }
    if let Some(token) = bearer_credential(value) {
        return token.to_owned();
    }
    if value.starts_with("AWS4-HMAC-SHA256") {
        return aws_credential_token(value).unwrap_or_else(|| value.to_owned());
    }
    value.to_owned()
}

fn authorization_header_token(value: &str) -> String {
    for prefix in ["Bearer ", "Basic ", "bearer "] {
        if value.starts_with(prefix) {
            return value.replace(prefix, "");
        }
    }
    if let Some(token) = bearer_credential(value) {
        return token.to_owned();
    }
    if value.starts_with("AWS4-HMAC-SHA256") {
        return aws_credential_token(value).unwrap_or_default();
    }
    String::new()
}

fn auth_token_from_headers(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers
        .get("x-litellm-api-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        return Some(litellm_header_token(value));
    }
    if let Some(value) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        return Some(authorization_header_token(value));
    }
    for name in [
        "api-key",
        "x-api-key",
        "x-goog-api-key",
        "ocp-apim-subscription-key",
    ] {
        if let Some(value) = headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn has_auth_credential(headers: &HeaderMap) -> bool {
    auth_token_from_headers(headers).is_some()
}

fn is_proxy_credential_header(name: &str) -> bool {
    [
        "authorization",
        "api-key",
        "x-api-key",
        "x-goog-api-key",
        "ocp-apim-subscription-key",
        "x-litellm-api-key",
    ]
    .iter()
    .any(|credential| name.eq_ignore_ascii_case(credential))
}

#[cfg(test)]
mod tests {
    use super::{
        agent_client, aws_credential_token, claude_code_client, claude_code_listed_id,
        claude_desktop_client, gemini_query_parameter,
    };
    use axum::http::{HeaderMap, HeaderValue};

    fn headers(rows: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in rows {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn agent_clients_follow_the_registry_and_boundary_rules() {
        for (name, value) in [
            ("user-agent", "Codex Desktop/0.142.3"),
            ("user-agent", "DSH Connect/1.0"),
            ("user-agent", "MiniMaxCode"),
            ("user-agent", "ZCode/3.14.0"),
            ("user-agent", "qodercli/1.1.0"),
            ("originator", "codex_cli_rs"),
            ("x-gateway-client", "claude-code"),
            ("x-young-router-client", "agent"),
        ] {
            assert!(agent_client(&headers(&[(name, value)])), "{name}: {value}");
        }
        for (name, value) in [
            ("user-agent", "curl/8.7.1"),
            ("user-agent", "Bun/1.3.14"),
            ("user-agent", "myzed/1.0"),
            ("user-agent", "xcontinue/1.0"),
            ("user-agent", "almanac/1.0"),
            ("x-gateway-client", "   "),
            ("x-young-router-client", ""),
        ] {
            assert!(!agent_client(&headers(&[(name, value)])), "{name}: {value}");
        }
        assert!(!agent_client(&HeaderMap::new()));
    }

    #[test]
    fn explicit_claude_client_headers_trim_surrounding_whitespace() {
        for value in ["claude-desktop", "Claude-Desktop", "  claude-desktop  "] {
            assert!(
                claude_desktop_client(&headers(&[("x-young-router-client", value)])),
                "{value}"
            );
        }
        for value in ["claude-code", "Claude-Code", "  claude-code  "] {
            assert!(
                claude_code_client(&headers(&[("x-gateway-client", value)])),
                "{value}"
            );
        }
        for value in ["", "   ", "other-client", "claude-code"] {
            assert!(
                !claude_desktop_client(&headers(&[("x-young-router-client", value)])),
                "{value}"
            );
        }
        for value in ["", "   ", "other-client", "claude-desktop"] {
            assert!(
                !claude_code_client(&headers(&[("x-gateway-client", value)])),
                "{value}"
            );
        }
    }

    #[test]
    fn claude_code_ids_preserve_claude_names_and_encode_other_routes() {
        assert_eq!(
            claude_code_listed_id("claude-opus-5-5", Some(1_000_000)),
            "claude-opus-5-5[1m]"
        );
        assert_eq!(
            claude_code_listed_id("CLAUDE-fable-5-2[1m]", Some(1_000_000)),
            "CLAUDE-fable-5-2[1m]"
        );
        assert_eq!(
            claude_code_listed_id("grok-4.7", Some(500_000)),
            "claude-router-67726f6b2d342e37"
        );
        assert_eq!(
            claude_code_listed_id("grok-4.7", Some(1_048_576)),
            "claude-router-67726f6b2d342e37[1m]"
        );
    }

    #[test]
    fn gemini_query_parameter_uses_the_last_decoded_occurrence() {
        assert_eq!(
            gemini_query_parameter("alt=sse&key=first&key=second%2Bvalue", "key"),
            Some("second+value".into())
        );
        assert_eq!(gemini_query_parameter("key=first&key=", "key"), None);
        assert_eq!(gemini_query_parameter("key=a+b", "key"), Some("a b".into()));
    }

    #[test]
    fn aws_credential_token_accepts_bearer_whitespace_and_stops_at_scope() {
        assert_eq!(
            aws_credential_token(
                "AWS4-HMAC-SHA256 Credential=Bearer   token-value/20261227/us-east-1/service/aws4_request"
            ),
            Some("token-value".into())
        );
        assert_eq!(
            aws_credential_token("AWS4-HMAC-SHA256 Credential=plain-key/20261227/us-east-1"),
            Some("plain-key".into())
        );
        assert_eq!(
            aws_credential_token("AWS4-HMAC-SHA256 Credential=Bearerish/20261227/us-east-1"),
            Some("Bearerish".into())
        );
    }
}
