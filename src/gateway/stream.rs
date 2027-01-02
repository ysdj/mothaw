use super::{native_terminal, sse_separator, stream_continuation};
use crate::runtime::{COMPACTION_START, HEAVY_START, KEEPALIVE, STALL};
use crate::{Shared, runtime::Runtime, wire::Wire, wire_response::Bridge};
use axum::{
    body::{Body, Bytes},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{collections::HashSet, future::Future, io, time::Duration};
use tokio::time::Instant;

type Limit = Option<Duration>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RejectedAnswer {
    TimeoutNotice,
    ToolMarkup,
}

impl RejectedAnswer {
    pub(super) fn message(self, value: &Value) -> String {
        match self {
            Self::TimeoutNotice => {
                let mut message =
                    "upstream returned a synthetic timeout notice instead of an answer".to_owned();
                if let Some(id) = value["id"].as_str().filter(|id| !id.is_empty()) {
                    message.push_str(&format!(" ({id})"));
                }
                message
            }
            Self::ToolMarkup => {
                "upstream leaked its native tool-call markup as answer text instead of a tool call"
                    .into()
            }
        }
    }

    pub(super) fn record(self, app: &Shared, trace_context: &Value, value: &Value) {
        let mut fields = json!({"upstream_response_id": value["id"]});
        let event = match self {
            Self::TimeoutNotice => {
                fields["response_id_type"] = json!(value["type"].as_str().unwrap_or_default());
                "upstream_synthetic_timeout_notice_rejected"
            }
            Self::ToolMarkup => "upstream_tool_call_markup_leak_rejected",
        };
        app.activity.record(
            "route-trace",
            super::codex_contract::route_trace_from_context(trace_context, event, fields),
        );
    }
}

fn timeout_guard_id(id: &str) -> bool {
    use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
    const MARKER: &str = "chatcmpl-timeout-guard";
    id.ends_with(MARKER)
        || id.strip_prefix("resp_").is_some_and(|encoded| {
            STANDARD_NO_PAD
                .decode(encoded.trim_end_matches('='))
                .is_ok_and(|decoded| String::from_utf8_lossy(&decoded).contains(MARKER))
        })
}

pub(super) fn rejected_answer(value: &Value) -> Option<RejectedAnswer> {
    if [&value["id"], &value["response"]["id"]]
        .iter()
        .any(|id| id.as_str().is_some_and(timeout_guard_id))
    {
        return Some(RejectedAnswer::TimeoutNotice);
    }
    let parts = value["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|choice| [&choice["message"]["content"], &choice["delta"]["content"]])
        .chain([&value["delta"], &value["text"], &value["output_text"]]);
    let mut result = None;
    for text in parts.filter_map(Value::as_str) {
        if text.trim_start().starts_with("[req_")
            && text.contains("**Request exceeded ")
            && text.contains(" limit**")
            && (text.contains("Recommended tools:")
                || text.contains("opencode, Claude Code, and Codex"))
        {
            return Some(RejectedAnswer::TimeoutNotice);
        }
        if text.contains("</| DSLM | calls>") || text.contains("</| DSLM | invoke>") {
            result = Some(RejectedAnswer::ToolMarkup);
        }
    }
    result
}

/// The id a Responses stream is announced under by this proxy before the
/// upstream has spoken.  Shared by every delivery attempt of one request.
pub(super) struct AnnouncedResponse {
    id: Option<String>,
    frames_sent: bool,
    announcement_point: bool,
    notify: std::sync::Arc<tokio::sync::Notify>,
}

impl Default for AnnouncedResponse {
    fn default() -> Self {
        Self {
            id: None,
            frames_sent: false,
            announcement_point: false,
            notify: std::sync::Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl AnnouncedResponse {
    /// The dispatcher is about to wait for the upstream's first frame.  Wake
    /// the delivery layer so the opening pair reaches the client first.
    pub(super) fn reach_announcement_point(&mut self) {
        self.announcement_point = true;
        self.notify.notify_waiters();
    }

    fn claim(&mut self) -> (String, bool) {
        let first = !self.frames_sent;
        self.frames_sent = true;
        let id = self
            .id
            .get_or_insert_with(|| format!("resp_{}", uuid::Uuid::new_v4().simple()))
            .clone();
        (id, first)
    }
}

fn announced_opening_values(id: &str, model: &str) -> [Value; 2] {
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut payload = json!({
        "id": id,
        "object": "response",
        "created_at": created_at,
        "status": "in_progress",
        "output": [],
    });
    if !model.is_empty() {
        payload["model"] = json!(model);
    }
    [
        json!({"type": "response.created", "response": payload.clone()}),
        json!({"type": "response.in_progress", "response": payload}),
    ]
}

fn announced_frame(value: &Value) -> Bytes {
    let kind = value["type"].as_str().unwrap_or_default();
    format!("event: {kind}\ndata: {value}\n\n")
        .into_bytes()
        .into()
}

/// Keep every delivered Responses frame under the id the client was told.
/// The upstream's own opening pair is dropped: one turn, one id.
pub(super) fn align_announced_response_frame(frame: &[u8], announced: &str) -> Option<Bytes> {
    let Some(mut value) = super::replay::frame_json(frame) else {
        return Some(Bytes::copy_from_slice(frame));
    };
    let kind = value["type"].as_str().unwrap_or_default().to_owned();
    if kind.is_empty() {
        return Some(Bytes::copy_from_slice(frame));
    }
    let response_id = value["response"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if matches!(kind.as_str(), "response.created" | "response.in_progress")
        && response_id != announced
    {
        return None;
    }
    if value["response"].is_object() && response_id != announced {
        value["response"]["id"] = Value::String(announced.to_owned());
        return Some(announced_frame(&value));
    }
    Some(Bytes::copy_from_slice(frame))
}

type StreamingRetryCallback = dyn Fn(
        &str,
        Option<Value>,
    ) -> std::pin::Pin<Box<dyn Future<Output = (Response, Option<String>)> + Send>>
    + Send
    + Sync;

pub(super) type StreamingRetry = std::sync::Arc<StreamingRetryCallback>;

/// The dispatcher owns the slot, never the callback that captures it.
/// Requests, returned streams and follow-ups provide the strong roots.
#[derive(Default)]
pub(super) struct StreamingRetrySlot(std::sync::OnceLock<std::sync::Weak<StreamingRetryCallback>>);

impl StreamingRetrySlot {
    pub(super) fn get(&self) -> Option<StreamingRetry> {
        self.0.get().and_then(std::sync::Weak::upgrade)
    }

    pub(super) fn set(&self, retry: &StreamingRetry) -> bool {
        self.0.set(std::sync::Arc::downgrade(retry)).is_ok()
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Timers {
    pub request: Limit,
    pub first: Limit,
    idle: Limit,
    heavy: Limit,
    heavy_idle: Limit,
    heavy_replay: bool,
    keepalive: Limit,
    no_progress: Limit,
    explicit_first: bool,
}

const NO_PROGRESS: &str = "YOUNG_ROUTER_STREAM_NO_PROGRESS_SECONDS";
const NO_PROGRESS_DEFAULT: f64 = 120.0;

/// Serialize just the fields sent as replay history, without allocating a
/// second copy of a potentially multi-megabyte image history.
#[cfg(test)]
pub(super) fn replay_bytes(body: &Value) -> usize {
    crate::responses_request::replay_payload_bytes(body).unwrap_or(0)
}

fn replay_text_chars_at(value: &Value, depth: usize) -> usize {
    if value.is_null() || depth > 12 {
        return 0;
    }
    match value {
        Value::String(text) => text.chars().count(),
        Value::Array(values) => values
            .iter()
            .map(|value| replay_text_chars_at(value, depth + 1))
            .sum(),
        Value::Object(values) => values
            .values()
            .map(|value| replay_text_chars_at(value, depth + 1))
            .sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

pub(super) fn replay_text_chars(body: &Value) -> usize {
    let keys: &[&str] = if body.get("input").is_some() {
        &["input", "instructions"]
    } else if body.get("messages").is_some() {
        &["messages", "system", "tools"]
    } else {
        return 0;
    };
    keys.iter()
        .filter_map(|key| body.get(*key).filter(|value| !value.is_null()))
        .map(|value| replay_text_chars_at(value, 0))
        .sum()
}

fn heavy_replay_with_weight(body: &Value, threshold: f64, weight: usize) -> bool {
    threshold > 0.0
        && (weight as f64 >= threshold || replay_text_chars(body) as f64 >= threshold / 2.0)
}

pub(super) fn heavy_replay(body: &Value, threshold: f64) -> bool {
    heavy_replay_with_weight(
        body,
        threshold,
        crate::responses_request::read_replay_payload_bytes(body).unwrap_or(0),
    )
}

/// A numeric timeout field the way Python's `float(value)` reads it: a
/// JSON number, a numeric string, or a JSON boolean (True == 1.0).
fn timeout_seconds_value(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_bool().map(|flag| if flag { 1.0 } else { 0.0 }))
        .or_else(|| value.as_str()?.trim().parse().ok())
}

fn override_seconds(body: &Value, name: &str) -> Limit {
    ["litellm_metadata", "metadata"]
        .into_iter()
        .find_map(|key| {
            let v = &body[key][name];
            let n = timeout_seconds_value(v)?;
            Duration::try_from_secs_f64(n)
                .ok()
                .filter(|d| !d.is_zero() && Instant::now().checked_add(*d).is_some())
        })
}

fn request_seconds(body: &Value, name: &str) -> Option<Limit> {
    let value = &body[name];
    let n = timeout_seconds_value(value)?;
    if !n.is_finite() {
        return None;
    }
    Some(
        (n > 0.0)
            .then(|| Duration::try_from_secs_f64(n).ok())
            .flatten()
            .filter(|duration| Instant::now().checked_add(*duration).is_some()),
    )
}

impl Timers {
    pub fn new(settings: &Runtime, body: &Value, streaming: bool) -> Self {
        let request = settings.request_timeout();
        if !streaming {
            return Self {
                request,
                ..Default::default()
            };
        }
        let replay_weight =
            Some(crate::responses_request::read_replay_payload_bytes(body).unwrap_or(0));
        Self::from_streaming_request(settings, body, replay_weight)
    }

    /// Build timers for the live gateway request.  Mirrors the original
    /// `_request_replay_payload_bytes` cache write into an existing
    /// `litellm_metadata` object so later hedge/inspection reads reuse it.
    pub fn new_cached(settings: &Runtime, body: &mut Value, streaming: bool) -> Self {
        let request = settings.request_timeout();
        if !streaming {
            return Self {
                request,
                ..Default::default()
            };
        }
        let compact = body["input"]
            .as_array()
            .is_some_and(|xs| xs.iter().any(|v| v["type"] == "compaction_trigger"));
        let weight = if !compact && settings.heavy_replay_threshold() > 0.0 {
            crate::responses_request::request_replay_payload_bytes(body)
        } else {
            crate::responses_request::read_replay_payload_bytes(body)
        };
        Self::from_streaming_request(settings, body, Some(weight.unwrap_or(0)))
    }

    fn from_streaming_request(
        settings: &Runtime,
        body: &Value,
        replay_weight: Option<usize>,
    ) -> Self {
        let request = settings.request_timeout();
        let compact = body["input"]
            .as_array()
            .is_some_and(|xs| xs.iter().any(|v| v["type"] == "compaction_trigger"));
        let threshold = settings.heavy_replay_threshold();
        let heavy_replay =
            !compact && heavy_replay_with_weight(body, threshold, replay_weight.unwrap_or(0));
        let heavy = settings.timeout(HEAVY_START).filter(|_| heavy_replay);
        let request_first = request_seconds(body, "stream_start_timeout_seconds");
        let first_override = request_first
            .or_else(|| override_seconds(body, "route_recovery_attempt_timeout_seconds").map(Some));
        let first = if request_first.is_some() {
            request_first.flatten()
        } else {
            first_override.flatten().or_else(|| {
                if compact {
                    settings.timeout(COMPACTION_START).or(request)
                } else {
                    settings.stream_start_timeout().or(request)
                }
            })
        };
        let mut idle = match request_seconds(body, "stream_idle_timeout_seconds") {
            Some(value) => value,
            None => settings.timeout(STALL),
        };
        if compact && idle.is_some() {
            idle = idle.max(first.or(request));
        }
        let mut timers = Self {
            request,
            first,
            idle,
            heavy,
            heavy_idle: heavy,
            heavy_replay,
            explicit_first: first_override.is_some() || request_first.is_some(),
            keepalive: override_seconds(body, "stream_keepalive_interval_seconds")
                .or_else(|| settings.timeout(KEEPALIVE)),
            no_progress: None,
        };
        timers.no_progress = timers.no_progress_budget(body);
        timers
    }
    fn no_progress_budget(&self, body: &Value) -> Limit {
        no_progress_budget_for(NO_PROGRESS_DEFAULT, body, self.gap(), self.start_limit())
    }
    pub fn start_limit(&self) -> Limit {
        let mut limit = self.first;
        if limit.is_some() && !self.explicit_first {
            limit = limit.max(self.heavy);
        }
        match (limit, self.request) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    pub fn start_timeout(&mut self) {
        self.heavy = None;
    }
    pub fn is_heavy(&self) -> bool {
        self.heavy_replay
    }
    pub(super) fn gap(&self) -> Limit {
        self.idle
            .map(|d| d.max(self.heavy_idle.unwrap_or_default()))
    }
}

fn no_progress_budget_for(default: f64, body: &Value, gap: Limit, start: Limit) -> Limit {
    if let Some(value) = override_seconds(body, "stream_no_progress_seconds") {
        return Some(value);
    }
    if let Ok(raw) = std::env::var(NO_PROGRESS) {
        let raw = raw.trim();
        if !raw.is_empty() {
            let seconds = raw.parse::<f64>().unwrap_or(default);
            return (seconds > 0.0)
                .then(|| Duration::try_from_secs_f64(seconds).ok())
                .flatten();
        }
    }
    let mut idle = gap.map(|d| d.as_secs_f64()).unwrap_or(0.0);
    if let Some(value) = request_seconds(body, "stream_idle_timeout_seconds") {
        idle = value.map(|d| d.as_secs_f64()).unwrap_or(0.0);
    }
    let mut start = start.map(|d| d.as_secs_f64()).unwrap_or(0.0);
    if let Some(value) = request_seconds(body, "stream_start_timeout_seconds") {
        start = value.map(|d| d.as_secs_f64()).unwrap_or(0.0);
    }
    Some(Duration::from_secs_f64(default.max(idle).max(start)))
}

pub(super) fn metadata(wire: Wire, phase: &str, sequence: u64) -> Bytes {
    if wire == Wire::Responses {
        let event =
            json!({"type":"response.metadata","metadata":{"phase":phase,"sequence":sequence}});
        format!("event: response.metadata\ndata: {event}\n\n").into()
    } else {
        format!(": young_router {phase} sequence={sequence}\n\n").into()
    }
}

fn heartbeat(wire: Wire, sequence: u64) -> Bytes {
    metadata(wire, "keepalive", sequence)
}

pub(super) fn terminal(wire: Wire, error: Value, response_id: Option<&str>) -> Bytes {
    match wire {
        Wire::Responses => {
            let mut response = json!({"status":"failed","error":error});
            if let Some(id) = response_id {
                response["id"] = id.into();
            }
            let event = json!({"type":"response.failed","response":response});
            format!("event: response.failed\ndata: {event}\n\n").into()
        }
        Wire::Messages => format!(
            "event: error\ndata: {}\n\n",
            json!({"type":"error","error":error})
        )
        .into(),
        _ => format!("data: {}\n\n", json!({"error":error})).into(),
    }
}

fn is_sse(response: &Response) -> bool {
    response
        .headers()
        .get("content-type")
        .and_then(|s| s.to_str().ok())
        .is_some_and(|s| s.contains("text/event-stream"))
}

// A chunk that carries only this router's own keepalive/metadata frames must
// not count as progress for the outer no-progress watchdog.
fn progress_neutral(chunk: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(chunk) else {
        return false;
    };
    let mut saw = false;
    for frame in text.split("\n\n") {
        if frame.trim().is_empty() {
            continue;
        }
        saw = true;
        let mut data = None;
        let mut comment = true;
        for line in frame.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                data = Some(rest.trim());
                comment = false;
            } else if line.trim().is_empty() || line.starts_with(':') || line.starts_with("event:")
            {
                continue;
            } else {
                comment = false;
            }
        }
        if !comment {
            let neutral = data
                .and_then(|data| serde_json::from_str::<Value>(data).ok())
                .is_some_and(|value| value["type"] == "response.metadata");
            if !neutral {
                return false;
            }
        }
    }
    saw
}

/// Read one delivered Responses SSE frame for the streaming image-generation
/// gate: whether it carries image-generation activity, and the text it states
/// (original ``_response_has_image_generation_activity`` + ``_response_text``).
fn image_generation_gate_scan(chunk: &[u8]) -> (bool, String) {
    let Ok(text) = std::str::from_utf8(chunk) else {
        return (false, String::new());
    };
    let mut activity = false;
    let mut fragments: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let data = rest.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        activity |= super::image_generation::response_has_image_generation_activity(&value);
        let fragment = super::image_generation::response_text_for_stream_gate(&value);
        if !fragment.is_empty() {
            fragments.push(fragment);
        }
    }
    (activity, fragments.join("\n"))
}

fn image_generation_gate_failed_terminal(chunk: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(chunk) else {
        return false;
    };
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty() && *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .any(|value| value["type"] == "response.failed" || value["response"]["status"] == "failed")
}

fn chunk_sets_network_wait(chunk: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(chunk) else {
        return false;
    };
    text.split("\n\n").any(|frame| {
        frame.lines().any(|line| {
            line.strip_prefix("data:").is_some_and(|data| {
                serde_json::from_str::<Value>(data.trim()).is_ok_and(|value| {
                    value["type"] == "response.metadata" && value["metadata"]["phase"] == "network"
                })
            })
        })
    })
}

// Keep the same dispatch future alive while sending heartbeats, including
// during pre-first-frame retries. Once the first heartbeat commits HTTP 200,
// any final dispatch failure must become an error on the client wire.
pub(super) async fn deliver(
    timers: Timers,
    wire: Wire,
    announced: Option<std::sync::Arc<std::sync::Mutex<AnnouncedResponse>>>,
    model: &str,
    dispatch: impl Future<Output = Response> + Send + 'static,
) -> Response {
    if wire == Wire::Responses
        && let Some(state) = announced
    {
        return deliver_announced_response(timers, state, model, dispatch).await;
    }
    let Some(interval) = timers.keepalive else {
        return dispatch.await;
    };
    let dispatch_started = Instant::now();
    let mut dispatch = Box::pin(dispatch);
    let ready = tokio::time::timeout(interval, &mut dispatch).await.ok();
    if let Some(response) = &ready
        && (!response.status().is_success() || !is_sse(response))
    {
        return ready.unwrap();
    }
    let (mut response, ready_body) = match ready {
        Some(response) => {
            let (parts, body) = response.into_parts();
            (Response::from_parts(parts, Body::empty()), Some(body))
        }
        None => (
            (
                [
                    ("content-type", "text/event-stream"),
                    ("cache-control", "no-cache"),
                ],
                Body::empty(),
            )
                .into_response(),
            None,
        ),
    };
    let deferred = ready_body.is_none().then(|| {
        let slot = super::request_log::DeferredAttempt::default();
        response.extensions_mut().insert(slot.clone());
        slot
    });
    let started = Instant::now();
    let no_progress = timers.no_progress;
    let stream = async_stream::stream! {
        let mut sequence=0;
        let mut last_progress=if wire == Wire::Messages { dispatch_started } else { started };
        let mut network_wait=false;
        let body=if let Some(body)=ready_body {body} else {
            loop {
                if no_progress.is_some_and(|budget| !network_wait && last_progress.elapsed() >= budget) {
                    yield Ok(terminal(wire,json!({"type":"api_error","code":"upstream_stream_idle_timeout","message":"Upstream stream idle timeout"}),None));
                    return;
                }
                sequence+=1;
                yield Ok::<Bytes,axum::Error>(heartbeat(wire,sequence));
                if let Ok(result)=tokio::time::timeout(interval,&mut dispatch).await {
                    if let Some(slot) = &deferred
                        && let Some(attempt) = result.extensions().get::<super::request_log::AttemptExtension>()
                    {
                        let _ = slot.0.set(attempt.clone());
                    }
                    if result.status().is_success() && is_sse(&result) {break result.into_body();}
                    let status=result.status();
                    let bytes=axum::body::to_bytes(result.into_body(),1024*1024).await.unwrap_or_default();
                    let error=serde_json::from_slice::<Value>(&bytes).ok().and_then(|mut v|v.get_mut("error").map(Value::take)).unwrap_or_else(|| json!({"type":"api_error","message":format!("Expected upstream event stream (HTTP {status})")}));
                    yield Ok(terminal(wire,error,None));return;
                }
            }
        };
        if wire != Wire::Messages { last_progress=Instant::now(); }
        let mut chunks=body.into_data_stream();
        loop {
            // Recovery comments can arrive more frequently than the heartbeat.
            // They must not extend the Messages no-progress deadline.
            let mut wait = interval;
            if wire == Wire::Messages && let Some(budget) = no_progress {
                let remaining = budget.saturating_sub(last_progress.elapsed());
                if remaining.is_zero() {
                    yield Ok(terminal(wire,json!({"type":"api_error","code":"upstream_stream_idle_timeout","message":"Upstream stream idle timeout"}),None));
                    return;
                }
                wait = wait.min(remaining);
            }
            match tokio::time::timeout(wait,chunks.next()).await {
            Ok(Some(chunk))=>{
                if let Ok(bytes)=&chunk {
                    let neutral=progress_neutral(bytes) || (wire == Wire::Messages && super::hedge::messages_opening(bytes));
                    if chunk_sets_network_wait(bytes) {network_wait=true;}
                    else if !neutral {network_wait=false;}
                    if !neutral {last_progress=Instant::now();}
                }
                yield chunk;
            }
            Ok(None)=>return,
            Err(_)=>{
                if no_progress.is_some_and(|budget| !network_wait && last_progress.elapsed() >= budget) {
                    yield Ok(terminal(wire,json!({"type":"api_error","code":"upstream_stream_idle_timeout","message":"Upstream stream idle timeout"}),None));
                    return;
                }
                sequence+=1;yield Ok(heartbeat(wire,sequence));
            }
        }}
    };
    *response.body_mut() = Body::from_stream(stream);
    response
}

async fn deliver_announced_response(
    timers: Timers,
    state: std::sync::Arc<std::sync::Mutex<AnnouncedResponse>>,
    model: &str,
    dispatch: impl Future<Output = Response> + Send + 'static,
) -> Response {
    let mut dispatch = Box::pin(dispatch);
    let notify = state.lock().unwrap().notify.clone();
    let notified = notify.notified();
    tokio::pin!(notified);
    if !state.lock().unwrap().announcement_point {
        tokio::select! {
            biased;
            _ = &mut notified => {}
            response = &mut dispatch => return response,
        }
    }
    let (id, first) = state.lock().unwrap().claim();
    let opening = if first {
        announced_opening_values(&id, model)
            .iter()
            .map(announced_frame)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let interval = timers.keepalive;
    let no_progress = timers.no_progress;
    // The announced opening commits the response before a deployment wins.
    // Preserve that winner's attempt just as the ordinary heartbeat path does.
    let deferred = super::request_log::DeferredAttempt::default();
    let winner_slot = deferred.clone();
    let stream = async_stream::stream! {
        for frame in opening {
            yield Ok::<Bytes, axum::Error>(frame);
        }
        let mut sequence = 0u64;
        let started = Instant::now();
        let mut last_progress = started;
        let mut network_wait = false;
        let body = if let Some(interval) = interval {
            loop {
                if no_progress.is_some_and(|budget| !network_wait && last_progress.elapsed() >= budget) {
                    yield Ok(terminal(Wire::Responses, json!({"type":"api_error","code":"upstream_stream_idle_timeout","message":"Upstream stream idle timeout"}), None));
                    return;
                }
                sequence += 1;
                yield Ok(heartbeat(Wire::Responses, sequence));
                if let Ok(result) = tokio::time::timeout(interval, &mut dispatch).await {
                    if let Some(attempt) = result.extensions().get::<super::request_log::AttemptExtension>() {
                        let _ = winner_slot.0.set(attempt.clone());
                    }
                    if result.status().is_success() && is_sse(&result) {
                        break result.into_body();
                    }
                    let status = result.status();
                    let bytes = axum::body::to_bytes(result.into_body(), 1024 * 1024).await.unwrap_or_default();
                    let error = serde_json::from_slice::<Value>(&bytes).ok()
                        .and_then(|mut value| value.get_mut("error").map(Value::take))
                        .unwrap_or_else(|| json!({"type":"api_error","message":format!("Expected upstream event stream (HTTP {status})")}));
                    yield Ok(terminal(Wire::Responses, error, None));
                    return;
                }
            }
        } else {
            let result = dispatch.await;
            if let Some(attempt) = result.extensions().get::<super::request_log::AttemptExtension>() {
                let _ = winner_slot.0.set(attempt.clone());
            }
            if result.status().is_success() && is_sse(&result) {
                result.into_body()
            } else {
                let status = result.status();
                let bytes = axum::body::to_bytes(result.into_body(), 1024 * 1024).await.unwrap_or_default();
                let error = serde_json::from_slice::<Value>(&bytes).ok()
                    .and_then(|mut value| value.get_mut("error").map(Value::take))
                    .unwrap_or_else(|| json!({"type":"api_error","message":format!("Expected upstream event stream (HTTP {status})")}));
                yield Ok(terminal(Wire::Responses, error, None));
                return;
            }
        };
        last_progress = Instant::now();
        let mut chunks = body.into_data_stream();
        if let Some(interval) = interval {
            loop {
                match tokio::time::timeout(interval, chunks.next()).await {
                    Ok(Some(chunk)) => {
                        if let Ok(bytes) = &chunk {
                            let neutral = progress_neutral(bytes);
                            if chunk_sets_network_wait(bytes) { network_wait = true; }
                            else if !neutral { network_wait = false; }
                            if !neutral { last_progress = Instant::now(); }
                        }
                        yield chunk;
                    }
                    Ok(None) => return,
                    Err(_) => {
                        if no_progress.is_some_and(|budget| !network_wait && last_progress.elapsed() >= budget) {
                            yield Ok(terminal(Wire::Responses, json!({"type":"api_error","code":"upstream_stream_idle_timeout","message":"Upstream stream idle timeout"}), None));
                            return;
                        }
                        sequence += 1;
                        yield Ok(heartbeat(Wire::Responses, sequence));
                    }
                }
            }
        } else {
            while let Some(chunk) = chunks.next().await {
                yield chunk;
            }
        }
    };
    let mut response = Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| axum::http::StatusCode::BAD_GATEWAY.into_response());
    response.extensions_mut().insert(deferred);
    response
}

pub(super) fn has_data(frame: &[u8]) -> bool {
    frame.split(|b| *b == b'\n').any(|line| {
        line.strip_prefix(b"data:")
            .is_some_and(|data| !data.trim_ascii().is_empty())
    })
}

fn raw_messages_chunk_events(mut bytes: &[u8]) -> Vec<Value> {
    let mut events = Vec::new();
    while let Some((len, separator)) = sse_separator(bytes) {
        if let Some(event) = super::replay::frame_json(&bytes[..len]) {
            events.push(event);
        }
        bytes = &bytes[len + separator..];
    }
    events
}

fn bridge_trace_event(
    part: &str,
    wire: Wire,
    client_wire: Wire,
    allow_reasoning: bool,
) -> Option<Value> {
    let event = super::replay::frame_json(part.as_bytes())?;
    if wire != Wire::Chat || client_wire != Wire::Responses {
        return Some(event);
    }
    let kind = event["type"].as_str().unwrap_or_default();
    // The original Chat bridge starts with one response.created frame.  The
    // proxy's announced opening pair is emitted outside the start buffer, so
    // the bridge's own in_progress frame must not enter its accounting.
    if kind == "response.in_progress" {
        return None;
    }
    if !allow_reasoning
        && (kind.starts_with("response.reasoning_summary_")
            || kind == "response.reasoning_text.delta"
            || matches!(
                kind,
                "response.output_item.added" | "response.output_item.done"
            ) && event["item"]["type"] == "reasoning")
    {
        return None;
    }
    Some(event)
}

fn observe_bridge_trace_part(
    trace: &mut Option<super::replay::StartBufferTrace>,
    app: &Shared,
    trace_context: &Value,
    part: &str,
    wire: Wire,
    client_wire: Wire,
    allow_reasoning: bool,
    output_budget: Option<u64>,
) {
    if trace.as_ref().is_none_or(|trace| trace.released()) {
        return;
    }
    let Some(event) = bridge_trace_event(part, wire, client_wire, allow_reasoning) else {
        return;
    };
    if let Some(fields) = trace.as_mut().and_then(|trace| {
        trace.observe(
            Some(&event),
            client_wire,
            client_wire,
            allow_reasoning,
            output_budget,
        )
    }) {
        app.activity.record(
            "route-trace",
            super::codex_contract::route_trace_from_context(
                trace_context,
                "responses_start_buffer_released",
                fields,
            ),
        );
    }
}

fn observe_answer(frame: &[u8], saw_answer: &mut bool) {
    let Some(event) = super::replay::frame_json(frame) else {
        return;
    };
    let kind = event["type"].as_str().unwrap_or_default();
    if matches!(
        kind,
        "response.output_text.delta"
            | "response.output_text.done"
            | "response.refusal.delta"
            | "response.function_call_arguments.delta"
    ) && event["delta"]
        .as_str()
        .or_else(|| event["text"].as_str())
        .is_some_and(|text| !text.trim().is_empty())
    {
        *saw_answer = true;
    }
    if matches!(
        kind,
        "response.output_item.added" | "response.output_item.done"
    ) && super::replay::output_item_has_usable_output(&event["item"])
    {
        *saw_answer = true;
    }
    if super::responses_terminal::is_completed_event(&event)
        && super::replay::completed_has_usable_output(&event)
    {
        *saw_answer = true;
    }
}

pub(super) fn visible_messages_output(frame: &[u8]) -> bool {
    let Some(event) = super::replay::frame_json(frame) else {
        return false;
    };
    match event["type"].as_str().unwrap_or_default() {
        "content_block_delta" => ["text", "thinking", "partial_json"].iter().any(|key| {
            event["delta"][*key]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
        }),
        "content_block_start" => {
            let block = &event["content_block"];
            matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use"))
                || block["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        }
        _ => false,
    }
}

fn value_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn chat_empty_stop_exempt(payload: &Value) -> bool {
    payload["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            choice.get("index").and_then(Value::as_i64).unwrap_or(0) == 0
                && ["refusal", "audio", "images"]
                    .iter()
                    .any(|key| value_truthy(&choice["delta"][*key]))
        })
    })
}

struct ChatEmptyStopState {
    check: bool,
    visible: bool,
    exempt: bool,
    chunks: usize,
}

impl ChatEmptyStopState {
    fn new(check: bool) -> Self {
        Self {
            check,
            visible: false,
            exempt: false,
            chunks: 0,
        }
    }

    // Returns the chunk count when this payload closes a Chat stop that
    // carried no visible answer anywhere in the attempt.
    fn observe(&mut self, payload: &Value) -> Option<usize> {
        if !self.check {
            return None;
        }
        self.chunks += 1;
        if super::antigravity::payload_has_visible_output(payload) {
            self.visible = true;
        }
        if chat_empty_stop_exempt(payload) {
            self.exempt = true;
        }
        if self.visible || self.exempt {
            return None;
        }
        let terminal = payload["choices"].as_array().is_some_and(|choices| {
            choices.iter().any(|choice| {
                choice.get("index").and_then(Value::as_i64).unwrap_or(0) == 0
                    && matches!(choice["finish_reason"].as_str(), Some("stop" | "length"))
            })
        });
        terminal.then_some(self.chunks)
    }
}

fn empty_chat_stop_message(model: &str) -> String {
    format!(
        "{model} ended this answer without adding any text. Send the message again or choose another model route."
    )
}

fn empty_chat_stop_terminal(model: &str) -> Bytes {
    terminal(
        Wire::Chat,
        json!({"type":"server_error","code":"upstream_stream_incomplete","message":empty_chat_stop_message(model)}),
        None,
    )
}

fn codex_fast_tier_stream_outcome(
    frame: &[u8],
    event: Option<&Value>,
    wire: Wire,
) -> Option<&'static str> {
    if let Some(event) = event {
        if super::codex_fast_tier::response_indicates_failure(event) {
            return Some("stream_failure");
        }
        let completed = match wire {
            Wire::Responses => super::responses_terminal::is_completed_event(event),
            Wire::Messages => event["type"] == "message_stop",
            Wire::Chat => event["choices"].as_array().is_some_and(|choices| {
                choices
                    .iter()
                    .any(|choice| !choice["finish_reason"].is_null())
            }),
            Wire::Images => false,
        };
        if completed {
            return Some("stream_completed");
        }
    }
    super::raw_sse_is_done(frame).then_some("stream_completed")
}

enum SystemPromptPreflight {
    Continue,
    Retry(Response),
}

fn chat_frame_is_terminal(frame: &[u8]) -> bool {
    if std::str::from_utf8(frame).is_ok_and(|text| {
        text.lines().any(|line| {
            line.strip_prefix("data:")
                .map(str::trim)
                .is_some_and(|data| data == "[DONE]")
        })
    }) {
        return true;
    }
    super::system_prompt_guard::chat_frame_value(frame).is_some_and(|value| {
        value["choices"].as_array().is_some_and(|choices| {
            choices
                .iter()
                .any(|choice| !choice["finish_reason"].is_null())
        })
    })
}

async fn preflight_system_prompt_stream(
    up: &mut reqwest::Response,
    pending: &mut Vec<u8>,
    state: &super::system_prompt_guard::State,
    request: &Value,
    route_id: &str,
    retry: Option<&StreamingRetry>,
    trace_context: &Value,
    app: &Shared,
    permit: &std::sync::Arc<std::sync::Mutex<Option<crate::concurrency::Permit>>>,
    request_log: Option<&super::request_log::Attempt>,
) -> SystemPromptPreflight {
    use super::system_prompt_guard::{MarkerStatus, marker_status};

    let mut raw = std::mem::take(pending);
    let mut cursor = 0usize;
    let mut visible = String::new();
    let mut status = MarkerStatus::Pending;
    let mut eof = false;
    let mut saw_terminal = false;
    loop {
        while let Some((len, separator)) = sse_separator(&raw[cursor..]) {
            let start = cursor;
            let end = start + len;
            let next = end + separator;
            if let Some(value) = super::system_prompt_guard::chat_frame_value(&raw[start..end]) {
                visible.push_str(&super::system_prompt_guard::chat_chunk_visible_text(&value));
                status = marker_status(&visible, &state.marker);
            }
            saw_terminal |= chat_frame_is_terminal(&raw[start..end]);
            cursor = next;
            if status != MarkerStatus::Pending {
                break;
            }
        }
        if status != MarkerStatus::Pending || eof {
            break;
        }
        match up.chunk().await {
            Ok(Some(bytes)) => {
                if let Some(attempt) = request_log {
                    attempt.observe_upstream_bytes(&bytes);
                }
                raw.extend_from_slice(&bytes);
            }
            Ok(None) | Err(_) => {
                eof = true;
                break;
            }
        }
    }

    if status == MarkerStatus::Pending {
        *pending = raw;
        return SystemPromptPreflight::Continue;
    }

    if status == MarkerStatus::Absent {
        let allow_retry = !state.injected;
        app.activity.record(
            "route-trace",
            super::codex_contract::route_trace_from_context(
                trace_context,
                "system_prompt_marker_missing",
                json!({
                    "deployment_id": route_id,
                    "injected": state.injected,
                    "retrying": allow_retry && retry.is_some(),
                }),
            ),
        );
        if allow_retry
            && let Some(retry) = retry
            && let Some(payload) =
                super::system_prompt_guard::build_retry_payload(request, state, route_id, true)
        {
            app.activity.record(
                "route-trace",
                super::codex_contract::route_trace_from_context(
                    trace_context,
                    "system_prompt_retry_start",
                    json!({
                        "method": "acompletion",
                        "target_deployment_id": route_id,
                    }),
                ),
            );
            permit.lock().unwrap().take();
            let (response, _) = retry(route_id, Some(payload)).await;
            return SystemPromptPreflight::Retry(response);
        }
        *pending = raw;
        return SystemPromptPreflight::Continue;
    }

    app.activity.record(
        "route-trace",
        super::codex_contract::route_trace_from_context(
            trace_context,
            "system_prompt_marker_present",
            json!({
                "deployment_id": route_id,
                "injected": state.injected,
            }),
        ),
    );
    let (removal_count, strip_more) =
        super::system_prompt_guard::marker_prefix_length(&visible, &state.marker);
    let mut transformed = Vec::with_capacity(raw.len());
    let mut frame_cursor = 0usize;
    let mut remaining = removal_count;
    while frame_cursor < cursor {
        let Some((len, separator)) = sse_separator(&raw[frame_cursor..cursor]) else {
            transformed.extend_from_slice(&raw[frame_cursor..cursor]);
            break;
        };
        let start = frame_cursor;
        let end = start + len;
        let next = end + separator;
        let (frame, left) =
            super::system_prompt_guard::trim_sse_frame_prefix(&raw[start..end], remaining);
        remaining = left;
        transformed.extend_from_slice(&frame);
        transformed.extend_from_slice(&raw[end..next]);
        frame_cursor = next;
    }

    if strip_more && !saw_terminal && !eof {
        let mut done = false;
        while !done && !eof {
            while let Some((len, separator)) = sse_separator(&raw[cursor..]) {
                let start = cursor;
                let end = start + len;
                let next = end + separator;
                let fragment = super::system_prompt_guard::chat_frame_value(&raw[start..end])
                    .map(|value| super::system_prompt_guard::chat_chunk_visible_text(&value))
                    .unwrap_or_default();
                let terminal = chat_frame_is_terminal(&raw[start..end]);
                if fragment.is_empty() {
                    transformed.extend_from_slice(&raw[start..next]);
                } else {
                    let leading = fragment
                        .chars()
                        .take_while(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'))
                        .count();
                    let (frame, _) = super::system_prompt_guard::trim_sse_frame_prefix(
                        &raw[start..end],
                        leading,
                    );
                    transformed.extend_from_slice(&frame);
                    transformed.extend_from_slice(&raw[end..next]);
                    done = leading < fragment.chars().count();
                }
                cursor = next;
                saw_terminal |= terminal;
                if done || saw_terminal {
                    done = true;
                    break;
                }
            }
            if done || eof {
                break;
            }
            match up.chunk().await {
                Ok(Some(bytes)) => {
                    if let Some(attempt) = request_log {
                        attempt.observe_upstream_bytes(&bytes);
                    }
                    raw.extend_from_slice(&bytes);
                }
                Ok(None) | Err(_) => break,
            }
        }
    }
    transformed.extend_from_slice(&raw[cursor..]);
    *pending = transformed;
    SystemPromptPreflight::Continue
}

pub(super) struct Delivery {
    pub app: Shared,
    pub request_log: Option<std::sync::Arc<super::request_log::Attempt>>,
    pub announced_response: Option<std::sync::Arc<std::sync::Mutex<AnnouncedResponse>>>,
    pub model: String,
    pub compact: bool,
    pub order: f64,
    pub wire: Wire,
    pub client_wire: Wire,
    pub bridge: Option<Bridge>,
    pub permit: crate::concurrency::Permit,
    pub timers: Timers,
    pub require_answer: bool,
    pub allow_reasoning: bool,
    pub codex: bool,
    pub codex_desktop: bool,
    pub required_call_choice: Option<String>,
    pub trailing_progress: usize,
    pub progress_loop_checkpoint: bool,
    pub lifecycle_choices: HashSet<String>,
    pub tool_search_recovery: bool,
    pub handoff_trailing: usize,
    pub handoff_goal_context: bool,
    pub trace_context: Value,
    pub trace_request: Value,
    pub route_key: Value,
    pub fast_tier_service_tier: Option<String>,
    pub web_search_request: Value,
    pub messages_search_blocks: Vec<Value>,
    pub claude_server_review: bool,
    pub affinity_session: Option<String>,
    pub route_id: String,
    pub replayed_reasoning: Vec<String>,
    pub tool_history: Option<crate::affinity::ToolHistory>,
    pub input_token_floor: Option<u64>,
    pub input_token_upper_bound: Option<u64>,
    pub output_budget: Option<u64>,
    pub audio: Option<super::audio::StreamState>,
    pub antigravity: Option<super::antigravity::StreamValidation>,
    pub empty_chat_stop: bool,
    pub streaming_retry: Option<StreamingRetry>,
    pub system_prompt: Option<(super::system_prompt_guard::State, Value)>,
    pub system_prompt_retry: Option<StreamingRetry>,
    pub gemini_sse: bool,
    pub native_gemini: bool,
    pub generation: Option<super::generation_runtime::StreamAdapter>,
    pub workbuddy_chat: bool,
    pub workbuddy_paid_notice: Option<String>,
}
impl Delivery {
    pub fn body(self, mut up: reqwest::Response, mut pending: Vec<u8>) -> Body {
        let Self {
            app,
            request_log,
            announced_response,
            model,
            compact,
            order,
            wire,
            client_wire,
            mut bridge,
            permit,
            timers,
            require_answer,
            allow_reasoning,
            codex,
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
            route_key,
            fast_tier_service_tier,
            web_search_request,
            messages_search_blocks,
            claude_server_review,
            affinity_session,
            route_id,
            replayed_reasoning,
            tool_history,
            input_token_floor,
            input_token_upper_bound,
            output_budget,
            audio,
            mut antigravity,
            empty_chat_stop,
            streaming_retry,
            system_prompt,
            system_prompt_retry,
            gemini_sse,
            native_gemini,
            generation,
            workbuddy_chat,
            workbuddy_paid_notice,
        } = self;
        if native_gemini {
            let held = std::sync::Arc::new(std::sync::Mutex::new(Some(permit)));
            let stream_hold = held.clone();
            let timing = request_log.clone();
            let chunks = up.bytes_stream();
            let mut body = Body::from_stream(async_stream::stream! {
                let _stream_hold = stream_hold;
                if !pending.is_empty() {
                    yield Ok::<Bytes, axum::Error>(Bytes::from(pending));
                }
                futures_util::pin_mut!(chunks);
                while let Some(chunk) = chunks.next().await {
                    if let Ok(bytes) = &chunk {
                        if let Some(attempt) = timing.as_deref() {
                            attempt.observe_upstream_bytes(bytes);
                        }
                    }
                    yield chunk.map_err(axum::Error::new);
                }
            });
            if let Some(generation) = generation {
                let release_hold = held.clone();
                body = super::generation_stream::wrap_stream_body(
                    body,
                    generation.protocol,
                    generation.routes,
                    generation.request,
                    generation.followup,
                    std::sync::Arc::new(move || {
                        release_hold.lock().unwrap().take();
                    }),
                );
            }
            return body;
        }
        let web_search_request = std::sync::Arc::new(web_search_request);
        let gap = timers.gap();
        let fallback_method =
            super::streaming_error_fallback::method_for(client_wire, web_search_request.as_ref())
                .map(|method| method.name())
                .unwrap_or("unknown");
        let bridged = bridge.is_some();
        let image_references = super::image_inputs::request_image_references(&web_search_request);
        let mut image_generation_gate_request = web_search_request.clone();
        let image_generation_gate_retry = streaming_retry.clone();
        let image_generation_gate_route_id = route_id.clone();
        let image_generation_gate_order = order;
        let image_generation_gate_route_key = route_key.clone();
        let image_generation_gate_cfg = app.config.read().unwrap().clone();
        let image_generation_gate_app = app.clone();
        let image_generation_gate_model = model.clone();
        let inner_trace_request = trace_request.clone();
        let image_generation_gate_on = client_wire == Wire::Responses
            && super::capability_state::request_has_image_generation_tool(
                &image_generation_gate_request,
            )
            && !(super::image_generation::request_forces_image_generation_tool(
                &image_generation_gate_request,
            ) && super::image_generation::request_already_attempted_streaming_fallback(
                &image_generation_gate_request,
            ));
        let workspace_handoff = (client_wire == Wire::Responses && codex)
            .then(|| super::codex_contract::codex_workspace::receipt_state(&web_search_request))
            .flatten();
        let announced = announced_response
            .as_ref()
            .map(|state| state.lock().unwrap().claim());
        let announced_id = announced.as_ref().map(|(id, _)| id.clone());
        let dsml_trace_app = app.clone();
        let dsml_trace_request = trace_request.clone();
        let dsml_trace_model = model.clone();
        let dsml_trace_route_id = route_id.clone();
        let dsml_trace_route_key = route_key.clone();
        let held = std::sync::Arc::new(std::sync::Mutex::new(Some(permit)));
        let held_inner = held.clone();
        let chunks = async_stream::stream! {
            if let Some((state, request)) = system_prompt.as_ref()
                && !state.marker.is_empty()
            {
                match preflight_system_prompt_stream(
                    &mut up,
                    &mut pending,
                    state,
                    request,
                    &route_id,
                    system_prompt_retry.as_ref(),
                    &trace_context,
                    &app,
                    &held_inner,
                    request_log.as_deref(),
                )
                .await
                {
                    SystemPromptPreflight::Continue => {}
                    SystemPromptPreflight::Retry(response) => {
                        if response.status().is_success() {
                            let mut body = response.into_body().into_data_stream();
                            while let Some(chunk) = body.next().await {
                                match chunk {
                                    Ok(bytes) => {
                                        if let Some(attempt) = request_log.as_deref() {
                                            attempt.observe_upstream_bytes(&bytes);
                                        }
                                        yield Ok::<Bytes, io::Error>(bytes)
                                    }
                                    Err(error) => {
                                        yield Err(io::Error::other(error));
                                        return;
                                    }
                                }
                            }
                        } else {
                            let status = response.status();
                            let bytes = axum::body::to_bytes(
                                response.into_body(),
                                1024 * 1024,
                            )
                            .await
                            .unwrap_or_default();
                            let error = serde_json::from_slice::<Value>(&bytes)
                                .ok()
                                .and_then(|mut value| {
                                    value.get_mut("error").map(Value::take)
                                })
                                .unwrap_or_else(|| {
                                    json!({
                                        "type":"api_error",
                                        "message":format!(
                                            "System prompt retry failed with HTTP {status}"
                                        ),
                                    })
                                });
                            yield Ok::<Bytes, io::Error>(terminal(
                                client_wire,
                                error,
                                None,
                            ));
                        }
                        return;
                    }
                }
            }
            if wire == Wire::Chat
                && let Some(notice) = workbuddy_paid_notice.as_deref()
            {
                let notice_chunk = json!({
                    "id": "workbuddy-paid-fallback",
                    "object": "chat.completion.chunk",
                    "created": 0,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "delta": {"content": notice},
                        "finish_reason": null,
                    }],
                });
                let mut prefixed = format!("data: {notice_chunk}\n\n").into_bytes();
                prefixed.extend_from_slice(&pending);
                pending = prefixed;
            }
            let mut client = (client_wire == Wire::Responses).then(|| {
                super::response_stream::ResponsesDelivery::new(codex, codex_desktop)
                    .required_call(required_call_choice, trailing_progress, &model)
                    .progress_loop_checkpoint(progress_loop_checkpoint)
                    .workspace_handoff(workspace_handoff)
                    .lifecycle_recovery(lifecycle_choices)
                    .tool_search_recovery(tool_search_recovery)
                    .handoff_summary(handoff_trailing, handoff_goal_context)
                    .responses_fragments(codex || allow_reasoning, codex)
                    .trace_context(trace_context.clone())
                    .restore_tools(&web_search_request)
                    .web_search_request(web_search_request.clone())
                    .image_input_references(&web_search_request)
                    .image_generation_request(&web_search_request)
                    .input_token_floor(input_token_floor)
                    .input_token_upper_bound(input_token_upper_bound)
                    .output_budget(output_budget)
                    .bridged(bridged)
                    .app(app.clone())
                    .route_id(&route_id)
                    .compact(compact)
                    .upstream_wire(wire)
            });
            if let Some((id, first)) = announced.as_ref() {
                let opening = announced_opening_values(id, &model);
                for value in &opening {
                    if let Some(client) = &mut client {
                        client.remember_created_response(value);
                    }
                }
                if *first {
                    app.activity.record(
                        "route-trace",
                        super::codex_contract::route_trace_from_context(
                            &trace_context,
                            "responses_response_announced_before_upstream",
                            json!({"response_id": id, "model": model}),
                        ),
                    );
                    for value in &opening {
                        yield Ok::<Bytes, io::Error>(announced_frame(&value));
                    }
                }
            }
            let mut deadline=gap.map(|d| Instant::now()+d);
            let mut id=None;
            let mut scan=0;
            let mut saw_reasoning=false;
            let mut saw_answer=false;
            let mut opening_delivered=false;
            let mut visible_chat=false;
            let mut stream_health_cleared=false;
            let mut continuation_text=String::new();
            let mut continuation_pending_terminal: Option<Value> = None;
            let mut continuation_usage_frame: Option<Vec<u8>> = None;
            let mut continuation_answered_tokens: Option<u64> = None;
            let mut continuation_pending_ceiling = false;
            let mut continuation_pending_closers: Vec<Vec<u8>> = Vec::new();
            let mut continuation_next_anthropic_index: usize = 0;
            let mut fast_tier_recorded=false;
            let raw_messages_chunks = wire == Wire::Messages
                && client_wire == Wire::Messages
                && !bridged;
            let mut transport_chunk_id = usize::from(!pending.is_empty());
            let mut traced_transport_chunk = 0usize;
            let mut start_buffer_trace =
                (antigravity.is_none()
                    && !super::capability_state::structured_compaction(
                        &web_search_request,
                    ))
                .then(super::replay::StartBufferTrace::default);
            let mut placeholders = super::historical_reasoning_note::AttemptPlaceholders::new(
                &web_search_request,
                codex,
            );
            let mut chat_stop=ChatEmptyStopState::new(empty_chat_stop && client_wire == Wire::Chat && wire == Wire::Chat && !bridged && antigravity.is_none());
            loop {
                let mut start=0;
                while let Some((len,sep))=sse_separator(&pending[scan..]) {
                    let end=scan+len;
                    let next=end+sep;
                    let normalized_frame = (wire == Wire::Responses)
                        .then(|| crate::wire_response::normalize_response_completed_frame(
                            &pending[start..end],
                            input_token_floor,
                            input_token_upper_bound,
                        ))
                        .flatten();
                    let shaped_frame = (workbuddy_chat && wire == Wire::Chat)
                        .then(|| super::workbuddy::normalize_chat_frame(&pending[start..end]))
                        .flatten();
                    let frame = shaped_frame
                        .as_deref()
                        .or(normalized_frame.as_deref())
                        .unwrap_or(&pending[start..end]);
                    let placeholder_event = if wire == Wire::Responses && client_wire == Wire::Responses {
                        super::replay::frame_json(frame)
                    } else {
                        None
                    };
                    let placeholder_values = placeholder_event
                        .as_ref()
                        .map(|event| placeholders.feed(event.clone()));
                    if placeholder_values
                        .as_ref()
                        .is_some_and(|values| values.iter().any(Value::is_null))
                    {
                        let error_frame = super::responses_terminal::failed_event(
                            &model,
                            "server_error",
                            "upstream_stream_incomplete",
                            super::historical_reasoning_note::MISSING_ANSWER_MESSAGE.to_owned(),
                        );
                        let raw = format!("event: response.failed\ndata: {error_frame}\n\n").into_bytes();
                        let outputs = if let Some(client) = &mut client {
                            client.push(&raw)
                        } else {
                            vec![raw]
                        };
                        for output in outputs {
                            yield Ok::<Bytes, io::Error>(output.into());
                        }
                        return;
                    }
                    let placeholder_values = placeholder_values.map(|values| {
                        values.into_iter().filter(|value| !value.is_null()).collect::<Vec<_>>()
                    });
                    if placeholder_values.as_ref().is_some_and(Vec::is_empty) {
                        start = next;
                        scan = next;
                        continue;
                    }
                    let rewritten_placeholders = placeholder_values
                        .as_ref()
                        .filter(|values| {
                            values.len() != 1
                                || values.first() != placeholder_event.as_ref()
                        });
                    let generated_placeholder_frames = rewritten_placeholders
                        .map(|values| values.to_vec());
                    if !bridged
                        && start_buffer_trace
                        .as_ref()
                        .is_some_and(|trace| !trace.released())
                    {
                        if let Some(fields) = start_buffer_trace.as_mut().and_then(|trace| {
                            if raw_messages_chunks {
                                if traced_transport_chunk == transport_chunk_id {
                                    return None;
                                }
                                traced_transport_chunk = transport_chunk_id;
                                let events = raw_messages_chunk_events(&pending[start..]);
                                trace.observe_chunk(
                                    &events,
                                    wire,
                                    client_wire,
                                    allow_reasoning,
                                    output_budget,
                                )
                            } else {
                                let trace_event = if wire == Wire::Responses
                                    && client_wire == Wire::Responses
                                {
                                    placeholder_event.clone()
                                } else {
                                    super::replay::frame_json(frame)
                                };
                                trace.observe(
                                    trace_event.as_ref(),
                                    wire,
                                    client_wire,
                                    allow_reasoning,
                                    output_budget,
                                )
                            }
                        }) {
                            app.activity.record(
                                "route-trace",
                                super::codex_contract::route_trace_from_context(
                                    &trace_context,
                                    "responses_start_buffer_released",
                                    fields,
                                ),
                            );
                        }
                    }
                    if has_data(frame) { deadline=gap.map(|d|Instant::now()+d); }
                    let frame_event = (require_answer && wire == Wire::Responses)
                        .then(|| super::replay::frame_json(frame))
                        .flatten();
                    let fast_tier_event = if fast_tier_service_tier.is_some() {
                        frame_event
                            .as_ref()
                            .cloned()
                            .or_else(|| super::replay::frame_json(frame))
                    } else {
                        None
                    };
                    if !fast_tier_recorded
                        && let Some(service_tier) = fast_tier_service_tier.as_deref()
                        && let Some(outcome) =
                            codex_fast_tier_stream_outcome(frame, fast_tier_event.as_ref(), wire)
                    {
                        fast_tier_recorded = true;
                        let mut fields = super::codex_fast_tier::result_trace_fields(
                            Some(service_tier),
                            fast_tier_event.as_ref(),
                            outcome,
                        );
                        if let Some(object) = fields.as_object_mut() {
                            object.insert("deployment_id".into(), json!(route_id));
                            object.insert("route_key".into(), route_key.clone());
                        }
                        app.activity.record(
                            "route-trace",
                            super::codex_contract::route_trace_from_context(
                                &trace_context,
                                "codex_fast_default_service_tier_result",
                                fields,
                            ),
                        );
                    }
                    if let Some(event) = &frame_event {
                        let kind = event["type"].as_str().unwrap_or_default();
                        if kind.starts_with("response.reasoning")
                            || matches!(kind, "response.output_item.added" | "response.output_item.done")
                                && event["item"]["type"] == "reasoning"
                        {
                            saw_reasoning = true;
                        }
                        if super::responses_terminal::is_completed_event(event)
                            && client_wire == Wire::Responses
                            && wire == Wire::Responses
                            && event["response"].is_object()
                        {
                            super::record_reasoning_feedback(
                                &app,
                                affinity_session.as_deref(),
                                &model,
                                &route_id,
                                &route_key,
                                &replayed_reasoning,
                                &event["response"],
                                &trace_context,
                            );
                            if kind == "response.completed"
                                && let Some(history) = &tool_history
                                && let Some(cached) = crate::affinity::tool_cache_sample(&event["response"]["usage"])
                            {
                                app.affinity.record_with_usage(&app.settings, affinity_session.as_deref(), &model, &route_id,
                                    route_key.as_str().unwrap_or(&route_id), &[], Some((history,cached)));
                            }
                        }
                    }
                    if let (Some(state), Some(event)) = (audio.as_ref(), frame_event.as_ref())
                        && let Some(failure) = state.observe(&app, event)
                        && failure == super::audio::StreamFailure::Refusal
                        && !state.compaction()
                        && !saw_answer
                        && state.all_routes_refused(&app)
                    {
                        let response_id = event["response"]["id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .or(id.as_deref());
                        for replacement in
                            super::audio::unavailable_frames(&model, response_id, opening_delivered)
                        {
                            yield Ok::<Bytes,io::Error>(replacement.into());
                        }
                        return;
                    }
                    let chunk_event = super::replay::frame_json(frame);
                    let successful_terminal = super::raw_sse_is_done(frame)
                        || chunk_event.as_ref().is_some_and(|event| {
                            matches!(event["type"].as_str(), Some("message_stop" | "response.completed"))
                                || event["response"]["status"] == "completed"
                        });
                    if successful_terminal && !stream_health_cleared {
                        stream_health_cleared = true;
                        let cfg = app.config.read().unwrap().clone();
                        if let Some(route) = cfg.routes.iter().find(|route| route.id == route_id) {
                            super::recovery::clear(
                                &app.settings,
                                &cfg.routes,
                                route,
                                Some(&super::recovery::CooldownTrace {
                                    activity: &app.activity,
                                    body: &web_search_request,
                                    exception: None,
                                }),
                            );
                        }
                    }
                    // Record route health before any wire bridge consumes a terminal
                    // error. Visible output prevents replay, but the next request
                    // still needs the failed deployment's cooldown.
                    if let Some(error) = chunk_event.as_ref()
                        .and_then(super::streaming_recovery::stream_chunk_error)
                        && let Some(failure) = super::recovery::stream_failure(&error, &app.settings)
                    {
                        let cfg = app.config.read().unwrap().clone();
                        if let Some(route) = cfg.routes.iter().find(|route| route.id == route_id) {
                            let _ = super::recovery::record(
                                &app.settings,
                                route,
                                failure,
                                compact,
                                cfg.group_deployment_count(&route.name),
                                Some(&super::recovery::CooldownTrace {
                                    activity: &app.activity,
                                    body: &web_search_request,
                                    exception: Some(super::streaming_recovery::stream_chunk_error_trace_exception(&error)),
                                }),
                            );
                        }
                    }
                    let rejection = chunk_event.as_ref().and_then(|event| {
                        let guard = rejected_answer(event)?;
                        guard.record(&app, &trace_context, event);
                        Some(json!({"error":{"status_code":502,"message":guard.message(event)}}))
                    });
                    if (rejection.is_some() || audio.is_none() && bridge.is_none())
                        && let Some(chunk_event) = rejection.as_ref().or(chunk_event.as_ref())
                        && let Some(chunk_error) =
                            super::streaming_recovery::stream_chunk_error(chunk_event)
                        && (!matches!(
                            chunk_event["type"].as_str().unwrap_or_default(),
                            "response.failed" | "response.incomplete" | "response.cancelled"
                        ) || chunk_event["type"] == "response.failed"
                            && chunk_error.reason == "upstream-input-modality-unsupported")
                    {
                        if let Some(client) = &mut client {
                            let outputs = client.finish_image_generation_completion(
                                "stream error after completed image generation output",
                            );
                            if !outputs.is_empty() {
                                for output in outputs {
                                    yield Ok::<Bytes, io::Error>(output.into());
                                }
                                return;
                            }
                        }
                        let chunk_status = chunk_error.status.unwrap_or(0);
                        let eligible = rejection.is_some() || super::streaming_error_fallback::is_eligible_response(
                            chunk_status,
                            chunk_error.text.as_bytes(),
                            &web_search_request,
                        );
                        if wire != Wire::Responses || eligible {
                            let pre_output = !opening_delivered
                                && !saw_reasoning
                                && !saw_answer
                                && !visible_chat;
                            if pre_output
                                && eligible
                                && let Some(retry) = streaming_retry.as_ref()
                            {
                                app.activity.record(
                                    "route-trace",
                                    super::codex_contract::route_trace_from_context(
                                        &trace_context,
                                        "streaming_error_fallback_start",
                                        json!({
                                            "method": fallback_method,
                                            "model": model,
                                            "deployment_id": route_id,
                                            "target_order": order,
                                            "excluded_deployment_ids": [route_id],
                                            "route_recovery_poll": false,
                                            "status": chunk_status,
                                            "reason": chunk_error.reason,
                                            "exception": {
                                                "status_code": chunk_status,
                                                "reason": chunk_error.reason,
                                                "message": chunk_error.text,
                                            },
                                            "request": inner_trace_request,
                                        }),
                                    ),
                                );
                                held_inner.lock().unwrap().take();
                                let (retry_response, _selected) = retry(&route_id, None).await;
                                if retry_response.status().is_success() {
                                    let mut fallback_body =
                                        retry_response.into_body().into_data_stream();
                                    while let Some(chunk) = fallback_body.next().await {
                                        match chunk {
                                            Ok(bytes) => yield Ok::<Bytes, io::Error>(bytes),
                                            Err(error) => {
                                                yield Err(io::Error::other(error));
                                                return;
                                            }
                                        }
                                    }
                                    return;
                                }
                                app.activity.record(
                                    "route-trace",
                                    super::codex_contract::route_trace_from_context(
                                        &trace_context,
                                        "streaming_error_fallback_error",
                                        json!({
                                            "method": fallback_method,
                                            "model": model,
                                            "deployment_id": route_id,
                                            "target_order": order,
                                            "excluded_deployment_ids": [route_id],
                                            "route_recovery_poll": false,
                                            "original_exception": {
                                                "status_code": chunk_status,
                                                "reason": chunk_error.reason,
                                                "message": chunk_error.text,
                                            },
                                            "exception": {"status_code": retry_response.status().as_u16()},
                                        }),
                                    ),
                                );
                            }
                            if !pre_output && wire != Wire::Responses && rejection.is_none() {
                                if raw_messages_chunks && chunk_event["type"] == "error" {
                                    yield Ok(Bytes::copy_from_slice(&pending[start..next]));
                                } else {
                                    yield Err(io::Error::other(chunk_error.text));
                                }
                                return;
                            }
                            let poll_attempt = ["litellm_metadata", "metadata"]
                                .iter()
                                .any(|key| {
                                    web_search_request
                                        .get(*key)
                                        .and_then(|metadata| {
                                            metadata.get("route_recovery_poll_attempt")
                                        })
                                        .and_then(Value::as_bool)
                                        == Some(true)
                                });
                            let error = if poll_attempt {
                                // The recovery poll classifies this frame as
                                // the attempt's failure, as the original does
                                // from the raw chunk exception. Preserve that
                                // exception's status and sentence without the
                                // synthesized wire type changing its meaning.
                                let mut error =
                                    json!({"message": chunk_error.text.as_str()});
                                if let Some(status) = chunk_error.status {
                                    error["status_code"] = json!(status);
                                }
                                error
                            } else if chunk_error.reason == "upstream-input-modality-unsupported" {
                                super::streaming_recovery::stream_chunk_error_payload(chunk_event)
                                    .expect("stream error has a payload")
                                    .clone()
                            } else {
                                json!({
                                    "type": "api_error",
                                    "code": chunk_error.reason,
                                    "message": chunk_error.text,
                                })
                            };
                            let frame = terminal(client_wire, error, id.as_deref());
                            let outputs = if let Some(client) = &mut client {
                                client.push(&frame)
                            } else {
                                vec![frame.to_vec()]
                            };
                            for output in outputs {
                                yield Ok::<Bytes, io::Error>(output.into());
                            }
                            if let Some(client) = &mut client {
                                for output in client.finish() {
                                    yield Ok::<Bytes, io::Error>(output.into());
                                }
                            }
                            return;
                        }
                    }
                    if let Some(b)=&mut bridge {
                        if let Some(event) = chunk_event.as_ref() {
                            let kind = event["type"].as_str().unwrap_or_default();
                            let initial_bytes = match kind {
                                "response.content_part.added" | "response.reasoning_summary_part.added" => {
                                    event["part"]["text"].as_str().map_or(0, str::len)
                                }
                                "response.output_item.added" => ["content", "summary"].iter()
                                    .filter_map(|field| event["item"][*field].as_array())
                                    .flatten()
                                    .filter_map(|part| part["text"].as_str())
                                    .map(str::len)
                                    .sum(),
                                _ => 0,
                            };
                            if initial_bytes > 0 {
                                app.activity.record(
                                    "route-trace",
                                    super::codex_contract::route_trace_from_context(
                                        &trace_context,
                                        "upstream_initial_content",
                                        json!({"deployment_id":route_id,"upstream_event_type":kind,"initial_bytes":initial_bytes}),
                                    ),
                                );
                            }
                        }
                        let parts = b.frame(&String::from_utf8_lossy(frame));
                        let wrapped_text_snapshots = b.take_wrapped_text_snapshots();
                        if wrapped_text_snapshots > 0 {
                            app.activity.record(
                                "route-trace",
                                super::codex_contract::route_trace_from_context(
                                    &trace_context,
                                    "upstream_wrapped_text_snapshot_reconciled",
                                    json!({"deployment_id":route_id,"count":wrapped_text_snapshots}),
                                ),
                            );
                        }
                        for part in &parts {
                            if let Some(event) = super::replay::frame_json(part.as_bytes())
                                && let Some(error) = super::streaming_recovery::stream_chunk_error_payload(&event)
                                && error["code"] == "upstream_stream_snapshot_mismatch"
                            {
                                app.activity.record(
                                    "route-trace",
                                    super::codex_contract::route_trace_from_context(
                                        &trace_context,
                                        "upstream_stream_snapshot_mismatch",
                                        json!({
                                            "deployment_id": route_id,
                                            "snapshot_kind": error["snapshot_kind"],
                                            "sent_bytes": error["sent_bytes"],
                                            "snapshot_bytes": error["snapshot_bytes"],
                                            "arguments_json_equivalent": error["arguments_json_equivalent"],
                                            "upstream_event_type": chunk_event.as_ref().map(|event| &event["type"]),
                                        }),
                                    ),
                                );
                            }
                            observe_bridge_trace_part(
                                &mut start_buffer_trace,
                                &app,
                                &trace_context,
                                part,
                                wire,
                                client_wire,
                                allow_reasoning,
                                output_budget,
                            );
                        }
                        let mut done = b.is_done();
                        for part in parts {
                            let outputs = if let Some(client) = &mut client {
                                client.push(part.as_bytes())
                            } else {
                                vec![part.into_bytes()]
                            };
                            visible_chat |= outputs
                                .iter()
                                .any(|output| {
                                    super::meaningful_chat_frame(output)
                                        || visible_messages_output(output)
                                });
                            for output in outputs {
                                if chat_stop.check
                                    && let Some(payload) = super::chat_payload(&output)
                                    && let Some(count) = chat_stop.observe(&payload)
                                {
                                    app.activity.record("route-trace", json!({"event":"empty_chat_completion","model":model,"order":order,"chunks":count}));
                                    yield Ok::<Bytes,io::Error>(empty_chat_stop_terminal(&model));
                                    return;
                                }
                                if let Some(check) = &mut antigravity
                                    && let Some(Err(message)) = check.observe(&output)
                                {
                                    let frame = terminal(
                                        Wire::Chat,
                                        json!({
                                            "type": "api_error",
                                            "code": "antigravity_invalid_completion",
                                            "message": message,
                                        }),
                                        None,
                                    );
                                    yield Ok::<Bytes,io::Error>(frame.to_vec().into());
                                    return;
                                }
                                if let Some(check) = &mut antigravity
                                    && let Some(count) = check.take_empty_chat_stop()
                                {
                                    app.activity.record("route-trace", json!({"event":"empty_chat_completion","model":model,"order":order,"chunks":count}));
                                    yield Ok::<Bytes,io::Error>(empty_chat_stop_terminal(&model));
                                    return;
                                }
                                let event = super::replay::frame_json(&output);
                                if event
                                    .as_ref()
                                    .and_then(|event| event["type"].as_str())
                                    .is_some_and(|kind| {
                                        matches!(
                                            kind,
                                            "response.created" | "response.in_progress"
                                        )
                                    })
                                {
                                    opening_delivered = true;
                                }
                                observe_answer(&output, &mut saw_answer);
                                if let (Some(state), Some(event)) = (
                                    audio.as_ref(),
                                    event
                                        .as_ref()
                                        .filter(|event| event["type"] == "response.failed"),
                                ) && let Some(failure) = state.observe(&app, event)
                                {
                                    done = true;
                                    if failure == super::audio::StreamFailure::Refusal
                                        && !state.compaction()
                                        && !saw_answer
                                        && state.all_routes_refused(&app)
                                    {
                                        let response_id = event["response"]["id"]
                                            .as_str()
                                            .filter(|id| !id.is_empty());
                                        for replacement in super::audio::unavailable_frames(
                                            &model,
                                            response_id,
                                            opening_delivered,
                                        ) {
                                            yield Ok::<Bytes,io::Error>(replacement.into());
                                        }
                                        return;
                                    }
                                }
                                yield Ok::<Bytes,io::Error>(output.into());
                            }
                        }
                        if done {
                            if let Some(check) = antigravity.as_ref()
                                && !check.is_terminal()
                            {
                                let frame = terminal(
                                    Wire::Chat,
                                    json!({
                                        "type": "api_error",
                                        "code": "upstream_stream_interrupted",
                                        "message": "Upstream stream ended before a terminal finish_reason",
                                    }),
                                    None,
                                );
                                yield Ok::<Bytes, io::Error>(frame.to_vec().into());
                                return;
                            }
                            if let Some(client) = &mut client {
                                for output in client.finish() {
                                    yield Ok::<Bytes,io::Error>(output.into());
                                }
                            }
                            return;
                        }
                    } else {
                        if continuation_pending_terminal.is_some() && super::raw_sse_is_done(frame) {
                            start = next;
                            scan = next;
                            continue;
                        }
                        let terminal_frame = native_terminal(frame, wire, &mut id);
                        let done = terminal_frame && !matches!(wire, Wire::Responses | Wire::Messages);
                        let continuation_value = if !bridged && wire == Wire::Chat {
                            super::chat_payload(frame)
                        } else if !bridged && wire == Wire::Messages {
                            super::replay::frame_json(frame)
                        } else {
                            None
                        };
                        if let Some(value) = &continuation_value {
                            if wire == Wire::Messages {
                                continuation_text
                                    .push_str(&stream_continuation::messages_delta_text(value));
                                if let Some(tokens) =
                                    stream_continuation::native_stream_usage_output_tokens(value)
                                {
                                    continuation_answered_tokens = Some(tokens);
                                }
                                if value.get("type").and_then(Value::as_str)
                                    == Some("content_block_start")
                                    && let Some(index) =
                                        value.get("index").and_then(Value::as_u64)
                                {
                                    continuation_next_anthropic_index =
                                        continuation_next_anthropic_index.max(index as usize + 1);
                                }
                            } else {
                                continuation_text
                                    .push_str(&stream_continuation::chat_delta_text(value));
                            }
                        }
                        let continuation_limited = continuation_value
                            .as_ref()
                            .and_then(stream_continuation::native_stream_output_limit_reason)
                            .is_some();
                        if continuation_pending_terminal.is_some() {
                            let usage_only = continuation_value.as_ref().is_some_and(|value| {
                                value.get("usage").is_some_and(Value::is_object)
                                    && value
                                        .get("choices")
                                        .and_then(Value::as_array)
                                        .is_none_or(|choices| choices.is_empty())
                            });
                            if usage_only {
                                continuation_answered_tokens = continuation_value
                                    .as_ref()
                                    .and_then(stream_continuation::native_stream_usage_output_tokens);
                                continuation_usage_frame = Some(pending[start..next].to_vec());
                                start = next;
                                scan = next;
                                continue;
                            }
                        }
                        if continuation_pending_terminal.is_some()
                            && wire == Wire::Messages
                            && continuation_value.as_ref().is_some_and(|value| {
                                value.get("type").and_then(Value::as_str) == Some("message_stop")
                            })
                        {
                            continuation_pending_closers.push(pending[start..next].to_vec());
                            start = next;
                            scan = next;
                            continue;
                        }
                        if continuation_pending_terminal.is_none()
                            && !continuation_limited
                            && wire == Wire::Chat
                            && client_wire == Wire::Chat
                            && !bridged
                            && !stream_continuation::request_is_continuation_round(&web_search_request)
                            && stream_continuation::stream_options_include_usage(&web_search_request)
                            && stream_continuation::request_is_continuable_native_stream(
                                &web_search_request,
                                wire,
                            )
                            && continuation_value.as_ref().is_some_and(|value| {
                                stream_continuation::chat_chunk_terminal(value)
                                    && !stream_continuation::chat_has_tool_call_activity(value)
                            })
                            && stream_continuation::text_has_visible_content(&continuation_text)
                        {
                            let chunk = continuation_value.as_ref().unwrap();
                            let (visible, pending_terminal) =
                                match stream_continuation::split_chat_finish_chunk(chunk) {
                                    Some((visible, terminal)) => (Some(visible), terminal),
                                    None => (None, chunk.clone()),
                                };
                            if let Some(visible) = visible {
                                let bytes = stream_continuation::chat_sse_frame(&visible);
                                visible_chat |= super::meaningful_chat_frame(&bytes)
                                    || visible_messages_output(&bytes);
                                let outputs = if let Some(client) = &mut client {
                                    client.push(&bytes)
                                } else {
                                    vec![bytes]
                                };
                                for output in outputs {
                                    yield Ok::<Bytes, io::Error>(output.into());
                                }
                            }
                            continuation_answered_tokens =
                                stream_continuation::native_stream_usage_output_tokens(chunk);
                            continuation_pending_terminal = Some(pending_terminal);
                            start = next;
                            scan = next;
                            continue;
                        }
                        if continuation_limited
                            && client_wire == Wire::Chat
                            && !stream_continuation::request_is_continuation_round(&web_search_request)
                            && stream_continuation::max_continuation_rounds(&app) > 0
                            && let Some(ceiling_chunk) = continuation_value.as_ref()
                        {
                            // Withhold the ceiling frame until the stream ends:
                            // the trailing usage frame that proves a route
                            // ceiling arrives after the finish_reason frame.
                            let (visible, terminal) =
                                match stream_continuation::split_chat_finish_chunk(ceiling_chunk) {
                                    Some((visible, terminal)) => (Some(visible), terminal),
                                    None => (None, ceiling_chunk.clone()),
                                };
                            if let Some(visible) = visible {
                                let bytes = stream_continuation::chat_sse_frame(&visible);
                                visible_chat |= super::meaningful_chat_frame(&bytes)
                                    || visible_messages_output(&bytes);
                                let outputs = if let Some(client) = &mut client {
                                    client.push(&bytes)
                                } else {
                                    vec![bytes]
                                };
                                for output in outputs {
                                    yield Ok::<Bytes, io::Error>(output.into());
                                }
                            }
                            if let Some(tokens) = stream_continuation::native_stream_usage_output_tokens(
                                ceiling_chunk,
                            ) {
                                continuation_answered_tokens = Some(tokens);
                            }
                            continuation_pending_terminal = Some(terminal);
                            continuation_pending_ceiling = true;
                            start = next;
                            scan = next;
                            continue;
                        }
                        if continuation_limited
                            && wire == Wire::Messages
                            && client_wire == Wire::Messages
                            && !stream_continuation::request_is_continuation_round(&web_search_request)
                            && stream_continuation::max_continuation_rounds(&app) > 0
                            && let Some(ceiling_chunk) = continuation_value.as_ref()
                        {
                            if let Some(tokens) =
                                stream_continuation::native_stream_usage_output_tokens(ceiling_chunk)
                            {
                                continuation_answered_tokens = Some(tokens);
                            }
                            continuation_pending_terminal = Some(ceiling_chunk.clone());
                            continuation_pending_ceiling = true;
                            start = next;
                            scan = next;
                            continue;
                        }
                        if continuation_pending_terminal.is_none()
                            && wire == Wire::Messages
                            && client_wire == Wire::Messages
                            && terminal_frame
                            && !stream_continuation::text_has_visible_content(&continuation_text)
                            && stream_continuation::request_is_continuable_native_stream(
                                &web_search_request,
                                wire,
                            )
                            && !stream_continuation::request_is_continuation_round(&web_search_request)
                            && stream_continuation::max_continuation_rounds(&app) > 0
                            && stream_continuation::continuation_decision_with_declined_trace(
                                &app,
                                &trace_context,
                                &web_search_request,
                                wire,
                                continuation_answered_tokens,
                                &continuation_text,
                            )
                            && let Some(value) = continuation_value.as_ref()
                        {
                            continuation_pending_terminal = Some(value.clone());
                            continuation_pending_ceiling = true;
                            start = next;
                            scan = next;
                            continue;
                        }
                        let outgoing = if generated_placeholder_frames.is_some() {
                            None
                        } else if wire == Wire::Responses && client.is_some() {
                            let mut combined = frame.to_vec();
                            combined.extend_from_slice(&pending[end..next]);
                            Some(combined)
                        } else if wire == Wire::Responses {
                            super::replay::public_reasoning_frame(frame, allow_reasoning).map(
                                |outgoing| {
                                    let mut combined = outgoing;
                                    combined.extend_from_slice(&pending[end..next]);
                                    combined
                                },
                            )
                        } else {
                            let mut out = frame.to_vec();
                            out.extend_from_slice(&pending[end..next]);
                            Some(out)
                        };
                        let mut outputs = outgoing.map_or_else(Vec::new, |frame| {
                            if let Some(client) = &mut client {
                                client.push(&frame)
                            } else {
                                vec![frame]
                            }
                        });
                        if let Some(values) = generated_placeholder_frames {
                            let mut generated = Vec::new();
                            for value in values {
                                let raw = format!(
                                    "event: {}\ndata: {value}\n\n",
                                    value["type"].as_str().unwrap_or("message")
                                );
                                if let Some(client) = &mut client {
                                    generated.extend(client.push(raw.as_bytes()));
                                } else {
                                    generated.push(raw.into_bytes());
                                }
                            }
                            outputs = generated;
                        }
                        opening_delivered |= outputs.iter().any(|output| {
                            super::replay::frame_json(output)
                                .and_then(|event| event["type"].as_str().map(str::to_owned))
                                .is_some_and(|kind| {
                                    matches!(
                                        kind.as_str(),
                                        "response.created" | "response.in_progress"
                                    )
                                })
                        });
                        visible_chat |= outputs
                            .iter()
                            .any(|output| {
                                super::meaningful_chat_frame(output)
                                    || visible_messages_output(output)
                            });
                        if require_answer && wire == Wire::Responses {
                            for output in &outputs {
                                observe_answer(output, &mut saw_answer);
                            }
                        }
                        // The Response delivery can turn a completed frame
                        // into its own terminal failure (for example a
                        // historical note without an answer).  That failure
                        // is the answer to this frame's missing-answer check.
                        let delivered_failure = outputs.iter().any(|output| {
                            super::replay::frame_json(output)
                                .is_some_and(|event| event["type"] == "response.failed")
                        });
                        if require_answer
                            && wire == Wire::Responses
                            && terminal_frame
                            && !saw_answer
                            && !delivered_failure
                            && frame_event.as_ref().is_some_and(|event| {
                                super::responses_terminal::is_completed_event(event)
                            })
                        {
                            let error_frame = terminal(
                                wire,
                                json!({"type":"server_error","code":"upstream_stream_interrupted","message":"Upstream stream ended without a deliverable answer"}),
                                id.as_deref(),
                            );
                            let error_outputs = if let Some(client) = &mut client {
                                client.push(&error_frame)
                            } else {
                                vec![error_frame.to_vec()]
                            };
                            for output in error_outputs {
                                yield Ok::<Bytes,io::Error>(output.into());
                            }
                            if let Some(client) = &mut client {
                                for output in client.finish() {
                                    yield Ok::<Bytes,io::Error>(output.into());
                                }
                            }
                            return;
                        }
                        for output in outputs {
                            if chat_stop.check
                                && let Some(payload) = super::chat_payload(&output)
                                && let Some(count) = chat_stop.observe(&payload)
                            {
                                app.activity.record("route-trace", json!({"event":"empty_chat_completion","model":model,"order":order,"chunks":count}));
                                yield Ok::<Bytes,io::Error>(empty_chat_stop_terminal(&model));
                                return;
                            }
                            if let Some(check) = &mut antigravity {
                                if !check.is_terminal() && super::raw_sse_is_done(&output) {
                                    let frame = terminal(
                                        Wire::Chat,
                                        json!({
                                            "type": "api_error",
                                            "code": "upstream_stream_interrupted",
                                            "message": "Upstream stream ended before a terminal finish_reason",
                                        }),
                                        None,
                                    );
                                    yield Ok::<Bytes,io::Error>(frame.to_vec().into());
                                    return;
                                }
                                if let Some(Err(message)) = check.observe(&output) {
                                    let frame = terminal(
                                        Wire::Chat,
                                        json!({
                                            "type": "api_error",
                                            "code": "antigravity_invalid_completion",
                                            "message": message,
                                        }),
                                        None,
                                    );
                                    yield Ok::<Bytes,io::Error>(frame.to_vec().into());
                                    return;
                                }
                                if let Some(count) = check.take_empty_chat_stop() {
                                    app.activity.record("route-trace", json!({"event":"empty_chat_completion","model":model,"order":order,"chunks":count}));
                                    yield Ok::<Bytes,io::Error>(empty_chat_stop_terminal(&model));
                                    return;
                                }
                            }
                            yield Ok::<Bytes,io::Error>(output.into());
                        }
                        if done {
                            if let Some(client) = &mut client {
                                for output in client.finish() {
                                    yield Ok::<Bytes,io::Error>(output.into());
                                }
                            }
                            return;
                        }
                        if terminal_frame {
                            if let Some(client) = &mut client {
                                for output in client.finish() {
                                    yield Ok::<Bytes,io::Error>(output.into());
                                }
                            }
                            return;
                        }
                    }
                    start=next;
                    scan=next;
                }
                pending.drain(..start);
                scan=pending.len().saturating_sub(3);
                let outcome=super::with_deadline(deadline,up.chunk()).await;
                if matches!(&outcome, Err(_) | Ok(Err(_)))
                    && let Some(client) = &mut client
                {
                    let outputs = client.finish_image_generation_completion(
                        "stream error after completed image generation output",
                    );
                    if !outputs.is_empty() {
                        for output in outputs {
                            yield Ok::<Bytes, io::Error>(output.into());
                        }
                        return;
                    }
                }
                if let Ok(Err(error)) = &outcome && stream_read_error_is_route_cut(error)
                {
                    let cfg = app.config.read().unwrap().clone();
                    if let Some(route) = cfg.routes.iter().find(|route| route.id == route_id) {
                        let _ = super::recovery::record(
                            &app.settings,
                            route,
                            super::recovery::Failure::RouteCut,
                            compact,
                            cfg.group_deployment_count(&route.name),
                            Some(&super::recovery::CooldownTrace {
                                activity: &app.activity,
                                body: &web_search_request,
                                exception: Some(super::trace_details::exception(
                                    route,
                                    wire,
                                    0,
                                    stream_read_error_chain_text(error).as_bytes(),
                                )),
                            }),
                        );
                    }
                }
                if matches!(&outcome, Ok(Ok(None)))
                    && wire == Wire::Responses
                    && client_wire == Wire::Responses
                {
                    let finished = placeholders.finish();
                    if finished.iter().any(Value::is_null) {
                        let error_frame = super::responses_terminal::failed_event(
                            &model,
                            "server_error",
                            "upstream_stream_incomplete",
                            super::historical_reasoning_note::MISSING_ANSWER_MESSAGE.to_owned(),
                        );
                        let raw = format!("event: response.failed\ndata: {error_frame}\n\n").into_bytes();
                        let outputs = if let Some(client) = &mut client {
                            client.push(&raw)
                        } else {
                            vec![raw]
                        };
                        for output in outputs {
                            yield Ok::<Bytes, io::Error>(output.into());
                        }
                        return;
                    }
                    for value in finished.into_iter().filter(|value| !value.is_null()) {
                        let raw = format!(
                            "event: {}\ndata: {value}\n\n",
                            value["type"].as_str().unwrap_or("message")
                        );
                        let raw = raw.into_bytes();
                        let outputs = if let Some(client) = &mut client {
                            client.push(&raw)
                        } else {
                            vec![raw]
                        };
                        for output in outputs {
                            observe_answer(&output, &mut saw_answer);
                            yield Ok::<Bytes, io::Error>(output.into());
                        }
                    }
                }
                let (code,message)=match outcome {
                    Ok(Ok(Some(bytes))) => {
                        if let Some(attempt) = request_log.as_deref() {
                            attempt.observe_upstream_bytes(&bytes);
                        }
                        pending.extend_from_slice(&bytes);
                        transport_chunk_id += 1;
                        continue;
                    }
                    Ok(Ok(None)) if !opening_delivered && !saw_reasoning && !saw_answer && !visible_chat && streaming_retry.is_some() => (
                        "upstream_stream_incomplete",
                        "Upstream stream ended before a terminal event",
                    ),
                    Ok(Ok(None))=>break,
                    Err(_)=>("upstream_stream_idle_timeout","Upstream stream idle timeout"),
                    Ok(Err(e)) if e.is_timeout()=>("upstream_request_timeout","Upstream response timeout"),
                    Ok(Err(_)) if !opening_delivered && !saw_reasoning && !saw_answer && !visible_chat && streaming_retry.is_some() => (
                        "upstream_stream_read_error",
                        "Upstream stream read error",
                    ),
                    // Keep transport failures on the protocol surface.  Returning an
                    // `io::Error` here closes an otherwise valid SSE response after
                    // visible output, so clients report a malformed or interrupted
                    // request instead of receiving the terminal failure event.
                    // The retry path below still handles this reason before any
                    // visible frame is delivered.
                    Ok(Err(_)) => (
                        "upstream_stream_read_error",
                        "Upstream stream read error",
                    ),
                };
                let image_generation_cfg = app.config.read().unwrap().clone();
                let image_tool_exhausted = (
                    super::capability_state::request_has_image_generation_tool(&web_search_request)
                    && {
                        let mut request = web_search_request.as_ref().clone();
                        super::image_generation::mark_image_generation_tool_exhaustion(
                            &app,
                            &image_generation_cfg,
                            &model,
                            &mut request,
                        )
                    }
                ) || super::image_generation::image_generation_tool_all_unsupported_marked(
                    &web_search_request,
                ) || super::image_generation::image_generation_tool_exhausted_for_request(
                    &web_search_request,
                );
                let idle_error = code == "upstream_stream_idle_timeout"
                    && super::recovery::record_idle_timeout(&app, &route_id, &web_search_request, compact).is_error();
                // Original streaming-error fallback: a route that returned
                // headers but failed before sending any observable response
                // frame does not own the turn.  Re-enter the same candidate
                // dispatcher with the failed route claimed; it then picks the
                // next ordered sibling.  Once any frame was delivered, replay
                // would duplicate client-visible output, so do not retry.
                if !opening_delivered
                    && !saw_reasoning
                    && !saw_answer
                    && !visible_chat
                    && !idle_error
                    && super::streaming_error_fallback::is_retryable_reason(code)
                    && let Some(retry) = streaming_retry.as_ref()
                {
                    app.activity.record(
                        "route-trace",
                        super::codex_contract::route_trace_from_context(
                            &trace_context,
                            "streaming_error_fallback_start",
                            json!({
                                "method": fallback_method,
                                "model": model,
                                "deployment_id": route_id,
                                "target_order": order,
                                "excluded_deployment_ids": [route_id],
                                "route_recovery_poll": false,
                                "status": 504,
                                "reason": code,
                                "exception": {"status_code": 504, "reason": code, "message": message},
                                "request": inner_trace_request,
                            }),
                        ),
                    );
                    let (retry_response, _selected) = retry(&route_id, None).await;
                    if retry_response.status().is_success() {
                        let mut fallback_body = retry_response.into_body().into_data_stream();
                        while let Some(chunk) = fallback_body.next().await {
                            match chunk {
                                Ok(bytes) => yield Ok::<Bytes, io::Error>(bytes),
                                Err(error) => {
                                    yield Err(io::Error::other(error));
                                    return;
                                }
                            }
                        }
                        return;
                    }
                    app.activity.record(
                        "route-trace",
                        super::codex_contract::route_trace_from_context(
                            &trace_context,
                            "streaming_error_fallback_error",
                            json!({
                                "method": fallback_method,
                                "model": model,
                                "deployment_id": route_id,
                                "target_order": order,
                                "excluded_deployment_ids": [route_id],
                                "route_recovery_poll": false,
                                "original_exception": {"status_code": 504, "reason": code, "message": message},
                                "exception": {"status_code": retry_response.status().as_u16()},
                            }),
                        ),
                    );
                }
                app.activity.record("route-trace",json!({"model":model,"order":order,"status":504,"reason":code}));
                if image_tool_exhausted && client_wire == Wire::Responses {
                    let message = super::image_generation::image_generation_tool_unavailable_message(
                        &app,
                        &image_generation_cfg,
                    );
                    let event = super::responses_terminal::failed_event(
                        &model,
                        "invalid_request_error",
                        "image_generation_tool_unavailable",
                        message,
                    );
                    let frame = format!("event: response.failed\ndata: {event}\n\n");
                    let outputs = if let Some(client) = &mut client {
                        client.push(frame.as_bytes())
                    } else {
                        vec![frame.into_bytes()]
                    };
                    for output in outputs {
                        yield Ok::<Bytes,io::Error>(output.into());
                    }
                    if let Some(client) = &mut client {
                        for output in client.finish() {
                            yield Ok::<Bytes,io::Error>(output.into());
                        }
                    }
                    return;
                }
                let (error_type, error_code, error_message) = if image_tool_exhausted {
                    (
                        "invalid_request_error",
                        "image_generation_tool_unavailable",
                        super::image_generation::image_generation_tool_unavailable_message(
                            &app,
                            &image_generation_cfg,
                        ),
                    )
                } else {
                    ("api_error", code, message.to_owned())
                };
                let error=json!({"type":error_type,"code":error_code,"message":error_message});
                if let Some(b)=&mut bridge {
                    for part in b.error(error) {
                        let outputs = if let Some(client) = &mut client {
                            client.push(part.as_bytes())
                        } else {
                            vec![part.into_bytes()]
                        };
                        for output in outputs {
                            yield Ok::<Bytes,io::Error>(output.into());
                        }
                    }
                } else {
                    let frame = terminal(wire, error, id.as_deref());
                    let outputs = if let Some(client) = &mut client {
                        client.push(&frame)
                    } else {
                        vec![frame.to_vec()]
                    };
                    for output in outputs {
                        yield Ok::<Bytes,io::Error>(output.into());
                    }
                }
                if let Some(client) = &mut client {
                    for output in client.finish() {
                        yield Ok::<Bytes,io::Error>(output.into());
                    }
                }
                return;
            }
            if let Some(pending_terminal) = continuation_pending_terminal.take() {
                let pending_ceiling = std::mem::take(&mut continuation_pending_ceiling);
                let implicit_limit =
                    stream_continuation::native_stream_usage_is_implicit_output_limit(
                        &web_search_request,
                        continuation_answered_tokens,
                    );
                if (pending_ceiling || implicit_limit)
                    && client_wire == wire
                    && matches!(wire, Wire::Chat | Wire::Messages)
                    && !stream_continuation::request_is_continuation_round(&web_search_request)
                    && stream_continuation::max_continuation_rounds(&app) > 0
                    && stream_continuation::continuation_decision_with_declined_trace(
                        &app,
                        &trace_context,
                        &web_search_request,
                        wire,
                        continuation_answered_tokens,
                        &continuation_text,
                    )
                    && let Some(retry) = streaming_retry.as_ref()
                {
                    let require_visible_text =
                        !stream_continuation::text_has_visible_content(&continuation_text);
                    if wire == Wire::Messages {
                        if stream_continuation::continuation_request_payload(
                            &web_search_request,
                            &continuation_text,
                            require_visible_text,
                            wire,
                        )
                        .is_some()
                        {
                            let mut continuation = Box::pin(stream_continuation::with_recovery_keepalives(|keepalives|
                                stream_continuation::continue_after_ceiling_messages(
                                    keepalives,
                                    &web_search_request,
                                    &continuation_text,
                                    require_visible_text,
                                    continuation_next_anthropic_index,
                                    continuation_answered_tokens,
                                    retry,
                                    &route_id,
                                    &model,
                                    &app,
                                    &trace_context,
                                )));
                            while let Some(frame_out) = continuation.next().await {
                                yield Ok::<Bytes, io::Error>(frame_out.into());
                            }
                            return;
                        }
                    } else {
                        let usage_accounting = continuation_usage_frame
                            .as_deref()
                            .and_then(super::chat_payload);
                        if stream_continuation::continuation_request_payload(
                            &web_search_request,
                            &continuation_text,
                            require_visible_text,
                            wire,
                        )
                        .is_some()
                        {
                            let mut continuation = Box::pin(stream_continuation::with_recovery_keepalives(|keepalives| stream_continuation::continue_after_ceiling(
                                keepalives,
                                &web_search_request,
                                wire,
                                &pending_terminal,
                                &continuation_text,
                                require_visible_text,
                                retry,
                                &route_id,
                                &model,
                                &app,
                                &trace_context,
                                usage_accounting.as_ref(),
                            )));
                            while let Some(frame_out) = continuation.next().await {
                                yield Ok::<Bytes, io::Error>(frame_out.into());
                            }
                            return;
                        }
                    }
                }
                let terminal_frame = if wire == Wire::Messages {
                    stream_continuation::messages_sse_frame(&pending_terminal)
                } else {
                    stream_continuation::chat_sse_frame(&pending_terminal)
                };
                yield Ok::<Bytes, io::Error>(terminal_frame.into());
                for closer in continuation_pending_closers.drain(..) {
                    yield Ok::<Bytes, io::Error>(closer.into());
                }
                if let Some(usage) = continuation_usage_frame.take() {
                    yield Ok::<Bytes, io::Error>(usage.into());
                }
                return;
            }
            if let Some(check) = antigravity.as_ref()
                && !check.is_terminal()
            {
                let frame = terminal(
                    Wire::Chat,
                    json!({
                        "type": "api_error",
                        "code": "upstream_stream_interrupted",
                        "message": "Upstream stream ended before a terminal finish_reason",
                    }),
                    None,
                );
                yield Ok::<Bytes,io::Error>(frame.to_vec().into());
                return;
            }
            if let Some(b)=&mut bridge {
                let mut parts = Vec::new();
                if !pending.is_empty() {
                    parts.extend(b.frame(&String::from_utf8_lossy(&pending)));
                }
                parts.extend(b.eof());
                for part in &parts {
                    observe_bridge_trace_part(
                        &mut start_buffer_trace,
                        &app,
                        &trace_context,
                        part,
                        wire,
                        client_wire,
                        allow_reasoning,
                        output_budget,
                    );
                }
                for part in parts {
                    let outputs = if let Some(client) = &mut client {
                        client.push(part.as_bytes())
                    } else {
                        vec![part.into_bytes()]
                    };
                    for output in outputs {
                        yield Ok::<Bytes,io::Error>(output.into());
                    }
                }
            } else if require_answer && wire == Wire::Responses && saw_reasoning && !saw_answer {
                let frame = terminal(
                    wire,
                    json!({"type":"server_error","code":"upstream_stream_interrupted","message":"Upstream stream ended without a deliverable answer"}),
                    id.as_deref(),
                );
                let outputs = if let Some(client) = &mut client {
                    client.push(&frame)
                } else {
                    vec![frame.to_vec()]
                };
                for output in outputs {
                    yield Ok::<Bytes,io::Error>(output.into());
                }
            } else if !pending.is_empty() {
                let pending: Vec<u8> = if workbuddy_chat && wire == Wire::Chat {
                    super::workbuddy::normalize_chat_frame(&pending)
                        .unwrap_or(pending)
                } else {
                    pending
                };
                let outputs = if let Some(client) = &mut client {
                    client.push(&pending)
                } else {
                    vec![pending]
                };
                for output in outputs {
                    yield Ok::<Bytes,io::Error>(output.into());
                }
            }
            if let Some(client) = &mut client {
                for output in client.finish() {
                    yield Ok::<Bytes,io::Error>(output.into());
                }
            }
        };
        let chunks = async_stream::stream! {
            let mut inner = Box::pin(chunks);
            if !image_generation_gate_on {
                while let Some(item) = inner.next().await {
                    yield item;
                }
                return;
            }
            let mut buffered: Vec<Bytes> = Vec::new();
            let mut text = String::new();
            let mut should_fallback = false;
            let mut should_passthrough = false;
            while let Some(item) = inner.next().await {
                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        if let Some(retry) = image_generation_gate_retry.as_ref() {
                            image_generation_gate_app.activity.record(
                                "route-trace",
                                super::codex_contract::route_trace(
                                    &image_generation_gate_request,
                                    "streaming_error_fallback_start",
                                    json!({
                                        "model": image_generation_gate_model,
                                        "deployment_id": image_generation_gate_route_id,
                                        "deployment_order": image_generation_gate_order,
                                        "route_key": image_generation_gate_route_key,
                                        "route_recovery_poll": false,
                                        "reason": "upstream_stream_read_error",
                                        "exception": {"reason": "upstream_stream_read_error", "message": error.to_string()},
                                    }),
                                ),
                            );
                            let (retry_response, _selected) =
                                retry(&image_generation_gate_route_id, None).await;
                            if retry_response.status().is_success() {
                                let mut fallback_body =
                                    retry_response.into_body().into_data_stream();
                                while let Some(chunk) = fallback_body.next().await {
                                    match chunk {
                                        Ok(bytes) => yield Ok::<Bytes, io::Error>(bytes),
                                        Err(error) => {
                                            yield Err(io::Error::other(error));
                                            return;
                                        }
                                    }
                                }
                                return;
                            }
                        }
                        yield Err(error);
                        return;
                    }
                };
                let (activity, chunk_text) = image_generation_gate_scan(&chunk);
                let failed_terminal = image_generation_gate_failed_terminal(&chunk);
                buffered.push(chunk);
                if activity || failed_terminal {
                    should_passthrough = true;
                    break;
                }
                if !chunk_text.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&chunk_text);
                    if super::image_generation::response_is_image_generation_policy_refusal(
                        &json!({"output_text": text}),
                    ) {
                        should_passthrough = true;
                        break;
                    }
                    if super::image_generation::response_is_image_generation_unavailable_refusal(
                        &json!({"output_text": text}),
                    ) {
                        should_fallback = true;
                        break;
                    }
                }
            }
            if should_passthrough {
                for chunk in buffered.drain(..) {
                    yield Ok::<Bytes, io::Error>(chunk);
                }
                while let Some(item) = inner.next().await {
                    yield item;
                }
                return;
            }
            if !should_fallback
                && super::image_generation::response_should_trigger_image_generation_fallback(
                    &json!({"output_text": text}),
                )
            {
                should_fallback = true;
            }
            if should_fallback {
                let image_generation_forced_request =
                    super::image_generation::request_forces_image_generation_tool(
                        &image_generation_gate_request,
                    );
                let mut payload = if image_generation_forced_request {
                    None
                } else {
                    let mut request = image_generation_gate_request.as_ref().clone();
                    super::image_generation::build_forced_image_generation_payload(
                        &mut request,
                        true,
                    )
                };
                if let Some(payload) = payload.as_mut() {
                    if let Some(object) = payload.as_object_mut() {
                        object.insert(
                            "_young_router_verified_fallback_deployment_ids".into(),
                            json!([image_generation_gate_route_id.clone()]),
                        );
                        object.insert("_target_order".into(), json!(image_generation_gate_order));
                    }
                }
                let mut image_generation_probe_failed =
                    image_generation_forced_request && payload.is_none();
                let mut probe = None;
                if let Some(payload) = payload
                    && let Some(retry) = image_generation_gate_retry.as_ref()
                {
                    let (response, _selected) =
                        retry(&image_generation_gate_route_id, Some(payload)).await;
                    if response.status().is_success() {
                        probe = Some(response.into_body().into_data_stream());
                    }
                }
                if let Some(mut probe) = probe {
                    let mut probe_buffer: Vec<Bytes> = Vec::new();
                    let mut probe_text = String::new();
                    let mut released = false;
                    let mut policy_refusal = false;
                    let mut probe_failed = false;
                    while let Some(item) = probe.next().await {
                        let chunk = match item {
                            Ok(chunk) => chunk,
                            Err(_) => {
                                probe_failed = true;
                                break;
                            }
                        };
                        if released {
                            yield Ok::<Bytes, io::Error>(chunk);
                            continue;
                        }
                        let (activity, chunk_text) = image_generation_gate_scan(&chunk);
                        probe_buffer.push(chunk);
                        if activity {
                            released = true;
                            for chunk in probe_buffer.drain(..) {
                                yield Ok::<Bytes, io::Error>(chunk);
                            }
                            continue;
                        }
                        if !chunk_text.is_empty() {
                            if !probe_text.is_empty() {
                                probe_text.push('\n');
                            }
                            probe_text.push_str(&chunk_text);
                            if super::image_generation::response_is_image_generation_policy_refusal(
                                &json!({"output_text": probe_text}),
                            ) {
                                policy_refusal = true;
                                break;
                            }
                            if super::image_generation::response_is_image_generation_unavailable_refusal(
                                &json!({"output_text": probe_text}),
                            ) {
                                probe_failed = true;
                                break;
                            }
                        }
                    }
                    if released {
                        return;
                    }
                    if policy_refusal {
                        for chunk in probe_buffer.drain(..) {
                            yield Ok::<Bytes, io::Error>(chunk);
                        }
                        return;
                    }
                    if !probe_failed
                        && super::image_generation::response_should_trigger_image_generation_fallback(
                            &json!({"output_text": probe_text}),
                        )
                    {
                        probe_failed = true;
                    }
                    if !probe_failed {
                        for chunk in probe_buffer.drain(..) {
                            yield Ok::<Bytes, io::Error>(chunk);
                        }
                        return;
                    }
                    image_generation_probe_failed = true;
                }
                if image_generation_probe_failed {
                    let gate_attempts =
                        super::image_generation::request_image_generation_tool_fallback_attempts(
                            &image_generation_gate_request,
                        );
                    image_generation_gate_app.activity.record(
                        "route-trace",
                        super::codex_contract::route_trace(
                            &image_generation_gate_request,
                            "image_generation_tool_runtime_fallback_next",
                            json!({
                                "model": image_generation_gate_model,
                                "deployment_id": image_generation_gate_route_id,
                                "deployment_order": image_generation_gate_order,
                                "route_key": image_generation_gate_route_key,
                                "request": trace_request.clone(),
                                "exception": super::trace_details::image_generation_runtime_fallback_exception_parts(
                                    &image_generation_gate_route_id,
                                    &image_generation_gate_route_key,
                                    image_generation_gate_order,
                                    wire,
                                ),
                                "attempts": gate_attempts
                            }),
                        ),
                    );
                    if let Some(key) =
                        super::capability_state::image_tool_unsupported_key_from_parts(
                            &image_generation_gate_route_id,
                            &image_generation_gate_route_key,
                        )
                    {
                        super::image_generation::remember_image_generation_tool_unsupported_metadata(
                            std::sync::Arc::make_mut(&mut image_generation_gate_request),
                            &key,
                        );
                        if let Some(state) =
                            super::capability_state::remember_image_tool_unsupported_parts(
                                &image_generation_gate_app,
                                &image_generation_gate_route_id,
                                &image_generation_gate_route_key,
                            )
                        {
                            let expires_at = state["expires_at"].as_f64().unwrap_or_default();
                            let detected_at = state["detected_at"].as_f64().unwrap_or_default();
                            image_generation_gate_app.activity.record(
                                "route-trace",
                                super::codex_contract::route_trace(
                                    &image_generation_gate_request,
                                    "image_generation_tool_unsupported_recorded",
                                    json!({
                                        "model": image_generation_gate_model,
                                        "deployment_id": image_generation_gate_route_id,
                                        "deployment_order": image_generation_gate_order,
                                        "route_key": image_generation_gate_route_key,
                                        "ttl_seconds": expires_at - detected_at,
                                        "expires_at": expires_at,
                                        "exception": super::trace_details::image_generation_runtime_fallback_exception_parts(
                                            &image_generation_gate_route_id,
                                            &image_generation_gate_route_key,
                                            image_generation_gate_order,
                                            wire,
                                        ),
                                    }),
                                ),
                            );
                        }
                    }
                    if super::capability_state::image_generation_tool_all_deployments_unsupported(
                        &image_generation_gate_app,
                        &image_generation_gate_cfg,
                        &image_generation_gate_model,
                        &image_generation_gate_request,
                    ) {
                        super::image_generation::mark_image_generation_all_deployments_unsupported(
                            std::sync::Arc::make_mut(&mut image_generation_gate_request),
                        );
                        image_generation_gate_app.activity.record(
                            "route-trace",
                            super::codex_contract::route_trace(
                                &image_generation_gate_request,
                                "image_generation_tool_all_deployments_unsupported",
                                json!({
                                    "model_group": image_generation_gate_model,
                                    "request": trace_request.clone(),
                                    "exception": super::trace_details::image_generation_all_deployments_unsupported_exception_parts(
                                        &image_generation_gate_route_id,
                                        &image_generation_gate_route_key,
                                        image_generation_gate_order,
                                        wire,
                                        &super::image_generation::image_generation_tool_unavailable_message(
                                            &image_generation_gate_app,
                                            &image_generation_gate_cfg,
                                        ),
                                    ),
                                    "attempts": super::image_generation::request_image_generation_tool_fallback_attempts(
                                        &image_generation_gate_request,
                                    )
                                }),
                            ),
                        );
                    }
                }
                // A failed forced probe is a route failure: let the same
                // dispatcher try the next ordered deployment, exactly as the
                // original runtime fallback exception does.
                if let Some(retry) = image_generation_gate_retry.as_ref() {
                    let (retry_response, _selected) =
                        retry(&image_generation_gate_route_id, None).await;
                    if retry_response.status().is_success() {
                        let mut fallback_body = retry_response.into_body().into_data_stream();
                        while let Some(chunk) = fallback_body.next().await {
                            match chunk {
                                Ok(bytes) => yield Ok::<Bytes, io::Error>(bytes),
                                Err(error) => {
                                    yield Err(io::Error::other(error));
                                    return;
                                }
                            }
                        }
                        return;
                    }
                }
                if super::capability_state::image_generation_tool_all_deployments_unsupported(
                    &image_generation_gate_app,
                    &image_generation_gate_cfg,
                    &image_generation_gate_model,
                    &image_generation_gate_request,
                ) || super::image_generation::image_generation_tool_exhausted_for_request(
                    &image_generation_gate_request,
                ) {
                    super::image_generation::mark_image_generation_all_deployments_unsupported(
                        std::sync::Arc::make_mut(&mut image_generation_gate_request),
                    );
                }
                let message = super::image_generation::image_generation_tool_unavailable_message(
                    &image_generation_gate_app,
                    &image_generation_gate_cfg,
                );
                let event = super::responses_terminal::failed_event(
                    &image_generation_gate_model,
                    "invalid_request_error",
                    "image_generation_tool_unavailable",
                    message,
                );
                let frame = format!("event: response.failed\ndata: {event}\n\n");
                yield Ok::<Bytes, io::Error>(frame.into_bytes().into());
                return;
            }
            for chunk in buffered.drain(..) {
                yield Ok::<Bytes, io::Error>(chunk);
            }
            while let Some(item) = inner.next().await {
                yield item;
            }
        };
        let chunks = async_stream::stream! {
            let mut inner = Box::pin(chunks);
            while let Some(chunk) = inner.next().await {
                let chunk = match chunk {
                    Ok(bytes) => match announced_id.as_deref() {
                        Some(id) => match align_announced_response_frame(&bytes, id) {
                            Some(bytes) => Ok(bytes),
                            None => continue,
                        },
                        None => Ok(bytes),
                    },
                    Err(error) => Err(error),
                };
                yield chunk.map(|bytes| {
                    if image_references.is_empty() {
                        bytes
                    } else {
                        super::image_inputs::sanitize_sse_frame_bytes(&bytes, &image_references).into()
                    }
                });
            }
        };
        let body = if gemini_sse {
            super::gemini_adapter::wrap_chat_sse_body(Body::from_stream(chunks))
        } else if client_wire == Wire::Messages {
            Body::from_stream(crate::anthropic_dsml::rewrite_messages_sse(
                chunks,
                messages_search_blocks,
                claude_server_review,
                dsml_trace_app,
                dsml_trace_request,
                dsml_trace_model,
                dsml_trace_route_id,
                dsml_trace_route_key,
            ))
        } else {
            Body::from_stream(chunks)
        };
        if let Some(generation) = generation {
            let release_slot = std::sync::Arc::new(move || {
                held.lock().unwrap().take();
            });
            super::generation_stream::wrap_stream_body(
                body,
                generation.protocol,
                generation.routes,
                generation.request,
                generation.followup,
                release_slot,
            )
        } else {
            body
        }
    }
}

#[cfg(test)]
#[path = "stream_memory_tests.rs"]
mod stream_memory_tests;
#[cfg(test)]
pub(crate) use stream_memory_tests::isolated_app;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn weak_retry_slots_keep_callbacks_usable_without_retaining_request_roots() {
        type TestDispatch = std::sync::Arc<
            dyn Fn(usize) -> std::pin::Pin<Box<dyn Future<Output = Response> + Send>> + Send + Sync,
        >;

        let streaming_slot = std::sync::Arc::new(StreamingRetrySlot::default());
        let system_prompt_slot = std::sync::Arc::new(StreamingRetrySlot::default());
        let dispatch_streaming_slot = streaming_slot.clone();
        let dispatch_system_prompt_slot = system_prompt_slot.clone();
        let payload = std::sync::Arc::new("synthetic retry payload".to_owned());
        let payload_weak = std::sync::Arc::downgrade(&payload);
        let dispatch_payload = payload.clone();
        let dispatcher: TestDispatch = std::sync::Arc::new(move |depth| {
            let streaming_slot = dispatch_streaming_slot.clone();
            let system_prompt_slot = dispatch_system_prompt_slot.clone();
            let payload = dispatch_payload.clone();
            Box::pin(async move {
                if depth == 0 {
                    assert!(streaming_slot.get().is_some());
                    assert!(system_prompt_slot.get().is_some());
                    let retry = streaming_slot.get().unwrap();
                    return retry("synthetic-route", Some(json!({"continuation": true})))
                        .await
                        .0;
                }
                Response::new(Body::from(payload.as_str().to_owned()))
            })
        });
        let make_retry = |dispatch: TestDispatch| -> StreamingRetry {
            std::sync::Arc::new(move |_route, body_override| {
                let dispatch = dispatch.clone();
                let depth = usize::from(body_override.is_some());
                Box::pin(async move { (dispatch(depth).await, Some("synthetic-route".into())) })
            })
        };
        let streaming_retry = make_retry(dispatcher.clone());
        let system_prompt_retry = make_retry(dispatcher.clone());
        assert!(streaming_slot.set(&streaming_retry));
        assert!(system_prompt_slot.set(&system_prompt_retry));
        let streaming_retry_weak = std::sync::Arc::downgrade(&streaming_retry);
        let system_prompt_retry_weak = std::sync::Arc::downgrade(&system_prompt_retry);
        let streaming_slot_weak = std::sync::Arc::downgrade(&streaming_slot);
        let system_prompt_slot_weak = std::sync::Arc::downgrade(&system_prompt_slot);

        let stream_callback = streaming_retry.clone();
        let system_callback = system_prompt_retry.clone();
        drop(streaming_retry);
        drop(system_prompt_retry);
        drop(dispatcher);
        drop(streaming_slot);
        drop(system_prompt_slot);
        drop(payload);

        for callback in [&stream_callback, &system_callback] {
            let (response, selected) = callback("synthetic-route", None).await;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            assert_eq!(selected.as_deref(), Some("synthetic-route"));
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), b"synthetic retry payload");
        }
        assert!(payload_weak.upgrade().is_some());
        assert!(streaming_slot_weak.upgrade().unwrap().get().is_some());
        assert!(system_prompt_slot_weak.upgrade().unwrap().get().is_some());

        drop(stream_callback);
        assert!(streaming_retry_weak.upgrade().is_none());
        assert!(streaming_slot_weak.upgrade().unwrap().get().is_none());
        assert!(system_prompt_slot_weak.upgrade().unwrap().get().is_some());
        assert!(payload_weak.upgrade().is_some());

        let mut cancelled_stream = Body::from_stream(async_stream::stream! {
            let _retry_root = system_callback;
            std::future::pending::<()>().await;
            yield Ok::<Bytes, io::Error>(Bytes::new());
        })
        .into_data_stream();
        assert!(futures_util::poll!(cancelled_stream.next()).is_pending());
        assert!(system_prompt_retry_weak.upgrade().is_some());
        drop(cancelled_stream);
        assert!(system_prompt_retry_weak.upgrade().is_none());
        assert!(streaming_slot_weak.upgrade().is_none());
        assert!(system_prompt_slot_weak.upgrade().is_none());
        assert!(payload_weak.upgrade().is_none());
    }

    #[test]
    fn weak_retry_slot_returns_none_when_unset_or_expired() {
        let slot = StreamingRetrySlot::default();
        assert!(slot.get().is_none());

        let retry: StreamingRetry =
            std::sync::Arc::new(|_, _| Box::pin(async { (Response::new(Body::empty()), None) }));
        assert!(slot.set(&retry));
        assert!(slot.get().is_some());
        drop(retry);
        assert!(slot.get().is_none());
    }

    #[tokio::test]
    async fn messages_recovery_keepalives_cannot_postpone_the_no_progress_deadline() {
        let timers = Timers {
            keepalive: Some(Duration::from_millis(50)),
            no_progress: Some(Duration::from_millis(120)),
            ..Timers::default()
        };
        let response = deliver(timers, Wire::Messages, None, "model", async {
            let chunks = async_stream::stream! {
                loop {
                    yield Ok::<_, io::Error>(Bytes::from_static(b": young_router route_recovery phase=attempt attempt=1\n\n"));
                    yield Ok(Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n"));
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            ([("content-type", "text/event-stream")], Body::from_stream(chunks)).into_response()
        })
        .await;
        let raw = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 1024 * 1024),
        )
        .await
        .unwrap()
        .unwrap();
        let events = std::str::from_utf8(&raw).unwrap();
        assert!(events.contains("event: ping"));
        assert_eq!(events.matches("event: error").count(), 1);
        assert!(events.contains("upstream_stream_idle_timeout"));
    }

    #[test]
    fn rejects_relay_timeout_identifiers_and_messages_but_not_quotes() {
        use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
        let wrapped = STANDARD_NO_PAD.encode("relay:chatcmpl-timeout-guard:1");
        let text = " [req_abc] **Request exceeded 4 min limit** Recommended tools: CLI";
        for value in [
            json!({"id":"deployment:chatcmpl-timeout-guard"}),
            json!({"response":{"id":format!("resp_{wrapped}")}}),
            json!({"choices":[{"message":{"content":text}}]}),
            json!({"delta":text}),
        ] {
            assert_eq!(rejected_answer(&value), Some(RejectedAnswer::TimeoutNotice));
        }
        for value in [
            json!({"id":"resp_invalid!!"}),
            json!({"text":format!("Example: {text}")}),
            json!({"choices":[{"delta":{"content":"[req_abc] **Request exceeded 4 min limit**"}}]}),
            json!({"output_text":"<| DSLM | calls>"}),
        ] {
            assert_eq!(rejected_answer(&value), None);
        }
        for value in [
            json!({"choices":[{"delta":{"content":"foo </| DSLM | invoke>"}}]}),
            json!({"output_text":"</| DSLM | calls>"}),
        ] {
            assert_eq!(rejected_answer(&value), Some(RejectedAnswer::ToolMarkup));
        }
    }

    #[test]
    fn text_dense_chat_replay_uses_the_character_floor() {
        let dense = json!({
            "messages":[{"role":"tool","content":"x".repeat(600)}],
            "stream":true
        });
        let ordinary = json!({
            "messages":[{"role":"tool","content":"x".repeat(500)}],
            "stream":true
        });
        assert!(replay_bytes(&dense) < 1024);
        assert_eq!(replay_text_chars(&dense), 604);
        assert_eq!(replay_text_chars(&ordinary), 504);
        assert!(heavy_replay(&dense, 1024.0));
        assert!(!heavy_replay(&ordinary, 1024.0));
        assert!(!heavy_replay(&dense, 0.0));
    }

    #[test]
    fn fractional_and_nan_thresholds_follow_the_original_float_comparisons() {
        let dense = json!({
            "messages":[{"role":"tool","content":"x".repeat(600)}],
            "stream":true
        });
        assert!(heavy_replay(&dense, 1208.0));
        assert!(!heavy_replay(&dense, 1208.5));
        assert!(!heavy_replay(&dense, f64::NAN));
        assert!(!heavy_replay(&dense, f64::INFINITY));
        assert!(!heavy_replay(&dense, -1.0));
    }

    #[test]
    fn replay_text_chars_counts_codepoints_and_stops_at_the_depth_limit() {
        let body = json!({
            "input":["你😀", {"text":"abc"}],
            "instructions":"four"
        });
        assert_eq!(replay_text_chars(&body), 2 + 3 + 4);
        let mut nested = json!("deep");
        for _ in 0..14 {
            nested = json!([nested]);
        }
        assert_eq!(replay_text_chars(&json!({"messages":nested})), 0);
    }

    #[test]
    fn a_heavy_replay_keeps_its_idle_budget_after_a_prior_start_timeout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            concat!(
                "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.05\n",
                "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.2\n",
                "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=0\n",
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS=0.6\n",
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=1024\n",
            ),
        )
        .unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let body = json!({
            "messages": [{"role": "user", "content": "x".repeat(4096)}],
            "stream": true,
        });
        let mut timers = Timers::new(&settings, &body, true);
        assert_eq!(timers.start_limit(), Some(Duration::from_secs_f64(0.6)));
        assert_eq!(timers.gap(), Some(Duration::from_secs_f64(0.6)));
        assert!(timers.is_heavy());

        timers.start_timeout();
        assert_eq!(timers.start_limit(), Some(Duration::from_secs_f64(0.2)));
        assert_eq!(timers.gap(), Some(Duration::from_secs_f64(0.6)));
        assert!(timers.is_heavy());
    }

    #[test]
    fn no_progress_budget_follows_raised_stream_budgets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("runtime-settings.env"),
            concat!(
                "YOUNG_ROUTER_STALL_TIMEOUT_SECONDS=0.05\n",
                "YOUNG_ROUTER_STREAM_START_TIMEOUT_SECONDS=0.05\n",
                "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS=0\n",
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_TIMEOUT_SECONDS=0.6\n",
                "YOUNG_ROUTER_HEAVY_REPLAY_STREAM_START_THRESHOLD_BYTES=1024\n",
            ),
        )
        .unwrap();
        let settings = Runtime::open(dir.path()).unwrap();
        let heavy = json!({
            "messages": [{"role": "user", "content": "x".repeat(4096)}],
            "stream": true,
        });
        let ordinary = json!({
            "messages": [{"role": "user", "content": "continue"}],
            "stream": true,
        });
        let timers = Timers::new(&settings, &heavy, true);
        assert_eq!(
            no_progress_budget_for(0.05, &heavy, timers.gap(), timers.start_limit()),
            Some(Duration::from_secs_f64(0.6))
        );
        let timers = Timers::new(&settings, &ordinary, true);
        assert_eq!(
            no_progress_budget_for(0.05, &ordinary, timers.gap(), timers.start_limit()),
            Some(Duration::from_secs_f64(0.05))
        );

        let long_gap = json!({
            "messages": [{"role": "user", "content": "continue"}],
            "stream": true,
            "stream_idle_timeout_seconds": 0.9,
        });
        assert_eq!(
            no_progress_budget_for(0.05, &long_gap, None, None),
            Some(Duration::from_secs_f64(0.9))
        );
        let metadata_override = json!({
            "messages": [{"role": "user", "content": "x".repeat(4096)}],
            "stream": true,
            "litellm_metadata": {"stream_no_progress_seconds": 0.07},
        });
        assert_eq!(
            no_progress_budget_for(
                0.05,
                &metadata_override,
                Some(Duration::from_secs(1)),
                Some(Duration::from_secs(1))
            ),
            Some(Duration::from_secs_f64(0.07))
        );
        assert_eq!(
            no_progress_budget_for(120.0, &json!({}), None, None),
            Some(Duration::from_secs_f64(120.0))
        );
    }

    #[test]
    fn timeout_fields_read_json_booleans_like_python_float() {
        let body = json!({"stream_idle_timeout_seconds": true});
        assert_eq!(
            request_seconds(&body, "stream_idle_timeout_seconds"),
            Some(Some(Duration::from_secs_f64(1.0)))
        );
        let off = json!({"stream_idle_timeout_seconds": false});
        assert_eq!(
            request_seconds(&off, "stream_idle_timeout_seconds"),
            Some(None)
        );
        let metadata = json!({
            "litellm_metadata": {"route_recovery_attempt_timeout_seconds": true}
        });
        assert_eq!(
            override_seconds(&metadata, "route_recovery_attempt_timeout_seconds"),
            Some(Duration::from_secs_f64(1.0))
        );
    }

    #[test]
    fn stream_read_error_text_detects_a_route_cut() {
        assert!(stream_read_error_text_is_route_cut(
            "error decoding response body: response payload is not completed: \
             <TransferEncodingError: 400, message='not enough data to satisfy transfer length header.'>"
        ));
        assert!(!stream_read_error_text_is_route_cut("connection refused"));
    }

    #[test]
    fn bridge_trace_accounting_only_observes_events_the_original_bridge_yields() {
        let frame = |value: Value| {
            format!(
                "event: {}\ndata: {value}\n\n",
                value["type"].as_str().unwrap_or_default()
            )
        };
        let chat = Wire::Chat;
        let responses = Wire::Responses;
        assert!(
            bridge_trace_event(
                &frame(json!({"type": "response.created", "response": {"id": "r"}})),
                chat,
                responses,
                false,
            )
            .is_some()
        );
        assert!(
            bridge_trace_event(
                &frame(json!({"type": "response.in_progress", "response": {"id": "r"}})),
                chat,
                responses,
                false,
            )
            .is_none()
        );
        let reasoning = frame(json!({
            "type": "response.output_item.added",
            "item": {"id": "rs_1", "type": "reasoning", "summary": []}
        }));
        assert!(bridge_trace_event(&reasoning, chat, responses, true).is_some());
        assert!(bridge_trace_event(&reasoning, chat, responses, false).is_none());
        let delta = frame(json!({
            "type": "response.reasoning_summary_text.delta",
            "item_id": "rs_1",
            "delta": "thought"
        }));
        assert!(bridge_trace_event(&delta, chat, responses, true).is_some());
        assert!(bridge_trace_event(&delta, chat, responses, false).is_none());
    }
}

pub(super) fn stream_read_error_is_route_cut(error: &reqwest::Error) -> bool {
    super::trace_classifier::trace_reason(0, stream_read_error_chain_text(error).as_bytes())
        == "upstream-truncated-stream"
}

#[cfg(test)]
fn stream_read_error_text_is_route_cut(text: &str) -> bool {
    super::trace_classifier::trace_reason(0, text.as_bytes()) == "upstream-truncated-stream"
}

pub(super) fn stream_read_error_chain_text(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        text.push(' ');
        text.push_str(&error.to_string());
        source = error.source();
    }
    text
}
