use crate::{Shared, config::Route, wire::Wire};
use axum::{
    body::{Body, Bytes},
    http::header::CONTENT_TYPE,
    response::Response,
};
use chrono::{SecondsFormat, Utc};
use futures_util::{StreamExt, stream};
use serde_json::{Map, Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn surface(wire: Wire) -> &'static str {
    match wire {
        Wire::Responses => "responses",
        Wire::Chat => "chat",
        Wire::Messages => "messages",
        Wire::Images => "image_generation",
    }
}

#[derive(Clone)]
pub(super) struct Spec {
    request_id: String,
    model: String,
    affinity_session: Option<String>,
    stream: bool,
    client_surface: &'static str,
    call_type: &'static str,
    session: Value,
    tool_types: Value,
    tool_names: Value,
    tool_count: u64,
    top_level_tool_count: u64,
    additional_tools_count: u64,
    tool_origins: Value,
    tool_choice: Value,
    has_web_search_tool: bool,
    has_image_generation_tool: bool,
    has_image_input: bool,
    router_response_cache_hit: Value,
}

impl Spec {
    pub(super) fn new(
        body: &Value,
        model: &str,
        path: &str,
        client_wire: Wire,
        streaming: bool,
    ) -> Self {
        let client_surface = surface(client_wire);
        let call_type = match client_wire {
            Wire::Responses => "aresponses",
            Wire::Messages if path.ends_with("/count_tokens") => "count_tokens",
            Wire::Messages => "amessages",
            Wire::Chat => "acompletion",
            Wire::Images => "aimage_generation",
        };
        Self::build(body, model, streaming, client_surface, call_type)
    }

    /// Gemini's public endpoint is adapted to a synthetic Chat request for
    /// dispatch.  Its log row still describes the original wire: LiteLLM's
    /// generateContent call types, the installed runtime's `responses` surface
    /// label, the endpoint's effective stream flag, and raw Gemini tool
    /// containers rather than the adapted Chat tools.
    pub(super) fn new_gemini(body: &Value, model: &str, path: &str) -> Self {
        Self::build(
            body,
            model,
            super::trace_details::gemini_streamed(body, path),
            "responses",
            super::trace_details::gemini_call_type(path),
        )
    }

    fn build(
        body: &Value,
        model: &str,
        streaming: bool,
        client_surface: &'static str,
        call_type: &'static str,
    ) -> Self {
        let request_id = super::context_window::request_id(body)
            .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
        let tools = super::trace_details::trace_tool_summary(body);
        let tool_choice = body.get("tool_choice").and_then(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| (!value.is_null()).then(|| value.to_string()))
        });
        let session = super::context_window::trace_session_value(body);
        Self {
            request_id,
            model: model.to_owned(),
            affinity_session: session["id"].as_str().map(str::to_owned),
            stream: streaming,
            client_surface,
            call_type,
            session,
            tool_types: tools["types"].clone(),
            tool_names: tools["names"].clone(),
            tool_count: tools["count"].as_u64().unwrap_or_default(),
            top_level_tool_count: tools["top_level_count"].as_u64().unwrap_or_default(),
            additional_tools_count: tools["additional_tools_count"].as_u64().unwrap_or_default(),
            tool_origins: tools["origins"].clone(),
            tool_choice: tool_choice.map_or(Value::Null, Value::String),
            has_web_search_tool: tools["has_web_search_tool"].as_bool().unwrap_or(false),
            has_image_generation_tool: tools["has_image_generation_tool"]
                .as_bool()
                .unwrap_or(false),
            has_image_input: tools["has_image_input"].as_bool().unwrap_or(false),
            router_response_cache_hit: body.get("cache_hit").cloned().unwrap_or(Value::Null),
        }
    }

    pub(super) fn with_affinity_session(mut self, session: Option<String>) -> Self {
        self.affinity_session = session;
        self
    }
}

/// Record a Gemini request that failed before a route was selected.  The
/// installed runtime keeps the original generateContent call type and stream
/// mode, but its pre-selection failure row does not materialize tool counts.
pub(super) fn record_unselected_gemini_failure(
    app: &Shared,
    body: &Value,
    model: &str,
    path: &str,
    routing_state: &str,
    error: Value,
) {
    let mut record = Map::new();
    let spec = Spec::new_gemini(body, model, path);
    let timestamp = now_iso();
    record.insert("ts".into(), json!(timestamp));
    record.insert("request_id".into(), json!(spec.request_id));
    if !model.is_empty() {
        record.insert("model_group".into(), json!(model));
        record.insert("public_model".into(), json!(model));
    }
    record.insert("call_type".into(), json!(spec.call_type));
    record.insert("client_surface".into(), json!(spec.client_surface));
    record.insert("upstream_surface".into(), json!(spec.client_surface));
    record.insert("stream".into(), json!(spec.stream));
    record.insert("status".into(), json!("failure"));
    record.insert("duration_ms".into(), json!(0));
    record.insert("routing_state".into(), json!(routing_state));
    record.insert("attempt_outcome".into(), json!("failed"));
    record.insert("tool_count".into(), json!(0));
    record.insert("top_level_tool_count".into(), json!(0));
    record.insert("additional_tools_count".into(), json!(0));
    for key in [
        "has_web_search_tool",
        "has_image_generation_tool",
        "has_image_input",
    ] {
        record.insert(key.into(), json!(false));
    }
    record.insert("response_cost".into(), json!(0.0));
    record.insert("error".into(), error);
    app.activity.record("requests", Value::Object(record));
}

#[derive(Clone)]
struct Selected {
    deployment_id: String,
    public_model: String,
    route_key: Value,
    provider: Value,
    upstream_model: String,
    api_key_name: Value,
    api_base_host: Value,
    deployment_order: Value,
    upstream_surface: &'static str,
}

struct State {
    selected: Option<Selected>,
    upstream_stream: Option<bool>,
    upstream_format: Option<&'static str>,
    attempt_started: Instant,
    sent: Option<Instant>,
    headers: Option<Instant>,
    first_chunk: Option<Instant>,
    upstream_output: UpstreamOutputTiming,
    attempt_started_wall: String,
    progress_written: bool,
    terminal_written: bool,
    first_output: Option<(Instant, String)>,
    collecting_progress: Option<Instant>,
    sse_buffer: String,
    saw_output: bool,
    last_usage: Option<Value>,
}

pub(super) struct Attempt {
    app: Shared,
    spec: Spec,
    state: Mutex<State>,
    // The attempt lives through dispatch and the last downstream body frame.
    #[cfg(target_os = "macos")]
    _active_message: Option<tokio::sync::watch::Receiver<()>>,
}

#[derive(Default)]
struct UpstreamOutputTiming {
    line: Vec<u8>,
    data: Vec<u8>,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl UpstreamOutputTiming {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn observe(&mut self, mut bytes: &[u8], now: Instant) {
        while !bytes.is_empty() {
            let Some(end) = bytes.iter().position(|byte| *byte == b'\n') else {
                self.line.extend_from_slice(bytes);
                break;
            };
            self.line.extend_from_slice(&bytes[..end]);
            self.observe_line(now);
            bytes = &bytes[end + 1..];
            if self.line.len() > 16 * 1024 * 1024 {
                self.line.clear();
                self.data.clear();
            }
        }
    }

    fn observe_line(&mut self, now: Instant) {
        let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
        if line.is_empty() {
            self.observe_event(now);
            self.data.clear();
        } else if let Some(data) = line.strip_prefix(b"data:") {
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data
                .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
        }
        self.line.clear();
    }

    fn observe_event(&mut self, now: Instant) {
        if self.data == b"[DONE]" || self.data.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Some(_) = serde_json::from_slice::<Value>(&self.data)
            .ok()
            .filter(event_produces_output)
        else {
            return;
        };
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    fn insert_measurement(&self, record: &mut Map<String, Value>, started: Instant) {
        if let Some(first) = self.first {
            record.insert(
                "token_generation_start_ms".into(),
                json!(first.duration_since(started).as_millis() as u64),
            );
        }
        if let Some(last) = self.last {
            record.insert(
                "token_generation_end_ms".into(),
                json!(last.duration_since(started).as_millis() as u64),
            );
        }
    }
}

/// The deltas that account for output tokens. Protocol envelopes, lifecycle
/// frames, usage-only chunks, and metadata do not advance the generation clock.
fn event_produces_output(event: &Value) -> bool {
    let nonempty = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
    let delta = &event["delta"];
    if let Some(choices) = event["choices"].as_array() {
        return choices.iter().any(|choice| {
            let delta = &choice["delta"];
            [
                "content",
                "reasoning_content",
                "reasoning",
                "refusal",
                "partial_json",
            ]
            .iter()
            .any(|key| nonempty(&delta[*key]))
                || delta["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                || delta["function_call"]
                    .as_object()
                    .is_some_and(|call| !call.is_empty())
                || ["thinking_blocks", "reasoning_items"].iter().any(|key| {
                    delta[*key]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                })
        });
    }
    if let Some(parts) = event["candidates"].as_array() {
        return parts.iter().any(|candidate| {
            candidate["content"]["parts"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(part_has_output))
        });
    }
    if event["type"] == "content_block_delta" {
        return nonempty(&delta["text"])
            || nonempty(&delta["thinking"])
            || nonempty(&delta["partial_json"]);
    }
    event["type"]
        .as_str()
        .is_some_and(|kind| kind.ends_with(".delta"))
        && (nonempty(delta) || nonempty(&event["text"]) || nonempty(&event["partial_json"]))
}

fn part_has_output(part: &Value) -> bool {
    ["text", "thought"]
        .iter()
        .any(|key| part[*key].as_str().is_some_and(|text| !text.is_empty()))
        || [
            "functionCall",
            "function_call",
            "inlineData",
            "inline_data",
            "executableCode",
            "codeExecutionResult",
        ]
        .iter()
        .any(|key| part.get(*key).is_some_and(|value| !value.is_null()))
}

#[derive(Clone)]
pub(super) struct AttemptExtension(pub(super) Arc<Attempt>);

// A heartbeat can commit the HTTP response before a racing deployment wins.
#[derive(Clone, Default)]
pub(super) struct DeferredAttempt(pub(super) Arc<std::sync::OnceLock<AttemptExtension>>);

impl Drop for Attempt {
    fn drop(&mut self) {
        // A cancelled dispatch never reaches the client response guard.
        self.abort("dispatch_cancelled");
    }
}

impl Attempt {
    pub(super) fn new(app: Shared, spec: Spec) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(target_os = "macos")]
            _active_message: (spec.call_type == "amessages")
                .then(|| app.service.active_messages.subscribe()),
            app,
            spec,
            state: Mutex::new(State {
                selected: None,
                upstream_stream: None,
                upstream_format: None,
                attempt_started: Instant::now(),
                sent: None,
                headers: None,
                first_chunk: None,
                upstream_output: UpstreamOutputTiming::default(),
                attempt_started_wall: now_iso(),
                progress_written: false,
                terminal_written: false,
                first_output: None,
                collecting_progress: None,
                sse_buffer: String::new(),
                saw_output: false,
                last_usage: None,
            }),
        })
    }

    pub(super) fn select(&self, route: &Route, wire: Wire) {
        let upstream_model = route.stored_model.clone();
        let host = reqwest::Url::parse(&route.base)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        let provider = route
            .info
            .get("provider")
            .cloned()
            .filter(|value| !value.is_null() && value.as_str() != Some(""))
            .unwrap_or_else(|| json!(route.custom_provider));
        let order = route.retry_order.map_or(route.order, |order| order);
        let route_key = route
            .info
            .get("route_key")
            .filter(|value| value.as_str().is_some_and(|text| !text.trim().is_empty()))
            .cloned()
            .unwrap_or_else(|| {
                let mut parts = vec![
                    format!("model={}", route.name.trim()),
                    format!(
                        "provider={}",
                        provider
                            .as_str()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .unwrap_or("unknown-provider")
                    ),
                    format!("upstream={}", route.stored_model.trim()),
                ];
                if let Some(host) = &host
                    && !host.trim().is_empty()
                {
                    parts.push(format!("host={}", host.trim()));
                }
                if let Some(key) = route.info.get("api_key_name").and_then(Value::as_str)
                    && !key.trim().is_empty()
                {
                    parts.push(format!("key={}", key.trim()));
                }
                parts.push(format!("order={}", order));
                json!(parts.join(" / "))
            });
        let selected = Selected {
            deployment_id: route.id.clone(),
            public_model: route.name.clone(),
            route_key,
            provider,
            upstream_model,
            api_key_name: route
                .info
                .get("api_key_name")
                .cloned()
                .unwrap_or(Value::Null),
            api_base_host: host.map_or(Value::Null, Value::String),
            deployment_order: json!(order),
            upstream_surface: surface(wire),
        };
        self.finish("failure", Some(json!({"reason":"route_switched"})));
        {
            let mut state = self.state.lock().unwrap();
            state.selected = Some(selected);
            state.upstream_stream = None;
            state.upstream_format = None;
            state.attempt_started = Instant::now();
            state.sent = None;
            state.headers = None;
            state.first_chunk = None;
            state.upstream_output.reset();
            state.attempt_started_wall = now_iso();
            state.progress_written = false;
            state.terminal_written = false;
            state.first_output = None;
            state.collecting_progress = None;
            state.sse_buffer.clear();
            state.saw_output = false;
            state.last_usage = None;
        }
    }

    pub(super) fn sending(&self, upstream_stream: bool) {
        let record = {
            let mut state = self.state.lock().unwrap();
            state.upstream_stream = Some(upstream_stream);
            state.sent = Some(Instant::now());
            state.headers = None;
            state.first_chunk = None;
            state.upstream_output.reset();
            state.upstream_format = None;
            state.first_output = None;
            state.collecting_progress = None;
            state.progress_written = false;
            let mut record = self.record(&state, "pending");
            let object = record.as_object_mut().unwrap();
            object.insert("ts".into(), json!(state.attempt_started_wall));
            object.insert("started_at".into(), json!(state.attempt_started_wall));
            record
        };
        self.app.activity.record("requests", record);
    }

    pub(super) fn set_upstream_model(&self, model: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(selected) = state.selected.as_mut() {
            selected.upstream_model = model.to_owned();
        }
    }

    pub(super) fn received_headers(&self) {
        self.state.lock().unwrap().headers = Some(Instant::now());
    }

    pub(super) fn pending_hedge_route(&self, headers_suffice: bool) -> Option<String> {
        let state = self.state.lock().unwrap();
        if state.sent.is_some()
            && !state.terminal_written
            && (!headers_suffice || state.headers.is_none())
        {
            state
                .selected
                .as_ref()
                .map(|selected| selected.deployment_id.clone())
        } else {
            None
        }
    }

    pub(super) fn received_first_chunk(&self) {
        self.state.lock().unwrap().first_chunk = Some(Instant::now());
    }

    /// Observe the provider's own SSE bytes before protocol conversion or
    /// client filtering. The output token count describes this raw stream, so
    /// its generation window must be measured here too.
    pub(super) fn observe_upstream_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.selected.is_none() || state.terminal_written {
            return;
        }
        state.upstream_output.observe(bytes, Instant::now());
    }

    pub(super) fn response_format(&self, format: &'static str) {
        self.state.lock().unwrap().upstream_format = Some(format);
    }

    pub(super) fn collecting(&self) {
        let record = {
            let mut state = self.state.lock().unwrap();
            state.collecting_progress = Some(Instant::now());
            if state.terminal_written || state.progress_written {
                return;
            }
            state.progress_written = true;
            state.first_output = Some((Instant::now(), now_iso()));
            let mut record = self.record(&state, "stream");
            record["ts"] = json!(now_iso());
            record["heartbeat"] = json!(true);
            record
        };
        self.app.activity.record("requests", record);
    }

    pub(super) fn collecting_within(&self, interval: std::time::Duration) -> bool {
        let state = self.state.lock().unwrap();
        !state.terminal_written
            && state
                .collecting_progress
                .is_some_and(|progress| progress.elapsed() < interval)
    }

    fn record(&self, state: &State, status: &str) -> Value {
        let mut record = Map::new();
        record.insert("request_id".into(), json!(self.spec.request_id));
        record.insert("model_group".into(), json!(self.spec.model));
        record.insert("public_model".into(), json!(self.spec.model));
        record.insert("call_type".into(), json!(self.spec.call_type));
        record.insert("client_surface".into(), json!(self.spec.client_surface));
        record.insert("upstream_surface".into(), json!(self.spec.client_surface));
        record.insert("stream".into(), json!(self.spec.stream));
        for (key, time) in [
            ("dispatch_ms", state.sent),
            ("upstream_headers_ms", state.headers),
            ("upstream_first_chunk_ms", state.first_chunk),
        ] {
            if let Some(at) = time {
                record.insert(
                    key.into(),
                    json!(at.duration_since(state.attempt_started).as_millis() as u64),
                );
            }
        }
        if let Some(stream) = state.upstream_stream {
            record.insert("upstream_stream".into(), json!(stream));
        }
        if let Some(format) = state.upstream_format {
            record.insert("upstream_format".into(), json!(format));
        }
        record.insert("status".into(), json!(status));
        if !self.spec.session.as_object().is_some_and(Map::is_empty) {
            record.insert("session".into(), self.spec.session.clone());
        }
        for (key, value) in [
            ("tool_types", &self.spec.tool_types),
            ("tool_names", &self.spec.tool_names),
            ("tool_origins", &self.spec.tool_origins),
            ("tool_choice", &self.spec.tool_choice),
            (
                "router_response_cache_hit",
                &self.spec.router_response_cache_hit,
            ),
        ] {
            if !value.is_null() && value.as_array().is_none_or(|items| !items.is_empty()) {
                record.insert(key.into(), value.clone());
            }
        }
        record.insert("tool_count".into(), json!(self.spec.tool_count));
        record.insert(
            "top_level_tool_count".into(),
            json!(self.spec.top_level_tool_count),
        );
        record.insert(
            "additional_tools_count".into(),
            json!(self.spec.additional_tools_count),
        );
        for (key, value) in [
            ("has_web_search_tool", self.spec.has_web_search_tool),
            (
                "has_image_generation_tool",
                self.spec.has_image_generation_tool,
            ),
            ("has_image_input", self.spec.has_image_input),
        ] {
            record.insert(key.into(), json!(value));
        }
        if let Some(selected) = &state.selected {
            record.insert("deployment_id".into(), json!(selected.deployment_id));
            record.insert("public_model".into(), json!(selected.public_model));
            record.insert("route_key".into(), selected.route_key.clone());
            record.insert("provider".into(), selected.provider.clone());
            record.insert("upstream_model".into(), json!(selected.upstream_model));
            record.insert("api_key_name".into(), selected.api_key_name.clone());
            record.insert("api_base_host".into(), selected.api_base_host.clone());
            record.insert("deployment_order".into(), selected.deployment_order.clone());
            record.insert("upstream_surface".into(), json!(selected.upstream_surface));
            record.insert("routing_state".into(), json!("selected"));
        }
        Value::Object(record)
    }

    fn finish_record(&self, state: &State, status: &str, error: Option<Value>) -> Value {
        let mut record = self.record(state, status);
        let object = record.as_object_mut().unwrap();
        object.insert("ts".into(), json!(now_iso()));
        object.insert(
            "duration_ms".into(),
            json!(state.attempt_started.elapsed().as_millis() as u64),
        );
        if status == "success" {
            object.insert("attempt_outcome".into(), json!("direct_delivery"));
            if let Some(usage) = state.last_usage.as_ref()
                && let Some(summary) = usage_summary(usage)
            {
                object.insert("usage".into(), summary);
            }
        } else if let Some(error) = error {
            object.insert("error".into(), error);
            object.insert("attempt_outcome".into(), json!("failed"));
        }
        if let Some((first, wall)) = &state.first_output {
            object.insert(
                "time_to_first_token_ms".into(),
                json!(first.duration_since(state.attempt_started).as_millis() as u64),
            );
            object.insert(
                "time_to_first_token_source".into(),
                json!("stream_output_observed"),
            );
            object.insert("first_stream_output_at".into(), json!(wall));
        }
        state
            .upstream_output
            .insert_measurement(object, state.attempt_started);
        record
    }

    pub(super) fn http_failure(&self, status: u16, bytes: &[u8]) {
        let reason = super::trace_details::trace_reason(status, bytes);
        let mut error = serde_json::from_slice::<Value>(bytes)
            .map(|value| event_error(&value, &reason))
            .unwrap_or_else(|_| json!({"reason":reason}));
        error["status_code"] = json!(status);
        self.finish("failure", Some(error));
    }

    fn finish(&self, status: &str, error: Option<Value>) {
        let record = {
            let mut state = self.state.lock().unwrap();
            if state.terminal_written || state.selected.is_none() {
                return;
            }
            state.terminal_written = true;
            self.finish_record(&state, status, error)
        };
        let cache_sample = (status == "success")
            .then(|| {
                Some((
                    record.get("usage")?.clone(),
                    record["deployment_id"].as_str()?.to_owned(),
                ))
            })
            .flatten();
        self.app.activity.record("requests", record);
        if let Some((usage, deployment_id)) = cache_sample {
            self.app.affinity.observe_cache_usage(
                &self.app.settings,
                self.spec.affinity_session.as_deref(),
                &self.spec.model,
                &deployment_id,
                &usage,
            );
        }
    }

    fn observe_frame(&self, bytes: &Bytes) {
        if bytes.is_empty() {
            return;
        }
        let progress = {
            let mut state = self.state.lock().unwrap();
            if state.selected.is_none() || state.terminal_written {
                return;
            }
            let progress = if !state.progress_written {
                state.progress_written = true;
                let mut record = self.record(&state, "stream");
                let object = record.as_object_mut().unwrap();
                object.insert("ts".into(), json!(now_iso()));
                object.insert("heartbeat".into(), json!(true));
                Some(record)
            } else {
                None
            };
            state.sse_buffer.push_str(&String::from_utf8_lossy(bytes));
            progress
        };
        if let Some(record) = progress {
            self.app.activity.record("requests", record);
        }
        loop {
            let line = {
                let mut state = self.state.lock().unwrap();
                let Some(position) = state.sse_buffer.find('\n') else {
                    break;
                };
                let line = state.sse_buffer[..position]
                    .trim_end_matches('\r')
                    .to_owned();
                state.sse_buffer.drain(..=position);
                line
            };
            self.observe_line(&line);
        }
    }

    fn observe_line(&self, line: &str) {
        let Some(data) = line.trim_start().strip_prefix("data:") else {
            return;
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.finish("success", None);
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let usage = event
            .get("usage")
            .filter(|value| value.is_object())
            .or_else(|| event["message"].get("usage").filter(|v| v.is_object()))
            .or_else(|| {
                event["response"]
                    .get("usage")
                    .filter(|value| value.is_object())
            })
            .or_else(|| event.get("usageMetadata").filter(|value| value.is_object()));
        let meaningful = self.frame_is_meaningful(&event);
        {
            let mut state = self.state.lock().unwrap();
            if let Some(usage) = usage {
                // Messages deltas are cumulative and may omit the opening input counts.
                if event["type"] == "message_delta"
                    && let Some(Value::Object(previous)) = state.last_usage.as_mut()
                    && let Value::Object(fields) = usage
                {
                    previous.extend(fields.clone());
                } else {
                    state.last_usage = Some(usage.clone());
                }
            }
            if meaningful {
                state.saw_output = true;
                if state.first_output.is_none() {
                    state.first_output = Some((Instant::now(), now_iso()));
                }
            }
        }
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let response_status = event["response"]["status"].as_str().unwrap_or_default();
        if kind == "response.completed"
            || kind == "message_stop"
            || gemini_finish_reason(&event).is_some()
            || (response_status == "completed" && kind.is_empty())
        {
            self.finish("success", None);
        } else if kind == "response.failed" || response_status == "failed" {
            let error = event_error(&event, "upstream_stream_failed");
            self.finish("failure", Some(error));
        } else if kind == "response.incomplete" || response_status == "incomplete" {
            let error = event_error(&event, "upstream_stream_incomplete");
            self.finish("failure", Some(error));
        } else if kind == "error" || event.get("error").is_some_and(|error| !error.is_null()) {
            let error = event_error(&event, "upstream_stream_error");
            self.finish("failure", Some(error));
        }
    }

    fn frame_is_meaningful(&self, event: &Value) -> bool {
        if let Some(kind) = event.get("type").and_then(Value::as_str) {
            if kind == "content_block_delta" {
                return ["text", "thinking", "partial_json"].iter().any(|field| {
                    event["delta"][*field]
                        .as_str()
                        .is_some_and(|part| !part.is_empty())
                });
            }
            if kind.ends_with(".delta") {
                for key in ["delta", "text", "partial_json"] {
                    if event
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
                    {
                        return true;
                    }
                }
            }
            if matches!(
                kind,
                "response.output_item.done" | "response.content_part.done"
            ) {
                return true;
            }
        }
        if let Some(choices) = event.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let delta = &choice["delta"];
                if ["content", "reasoning_content", "reasoning", "refusal"]
                    .iter()
                    .any(|key| {
                        delta[*key]
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty())
                    })
                    || delta["thinking_blocks"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                    || delta["reasoning_items"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                    || delta["tool_calls"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                {
                    return true;
                }
            }
        }
        gemini_frame_is_meaningful(event)
    }

    fn stream_eof(&self) {
        if self.spec.call_type == "amessages" {
            // message_stop or an explicit error already settled complete streams.
            self.finish(
                "failure",
                Some(json!({"reason":"native_stream_incomplete"})),
            );
            return;
        }
        let write = {
            let mut state = self.state.lock().unwrap();
            if state.terminal_written || state.selected.is_none() {
                false
            } else {
                state.terminal_written = true;
                true
            }
        };
        if !write {
            return;
        }
        let record = {
            let state = self.state.lock().unwrap();
            if state.saw_output || !state.progress_written {
                self.finish_record(&state, "success", None)
            } else {
                self.finish_record(
                    &state,
                    "failure",
                    Some(json!({"reason":"upstream_stream_empty"})),
                )
            }
        };
        self.app.activity.record("requests", record);
    }

    fn abort(&self, reason: &str) {
        let record = {
            let mut state = self.state.lock().unwrap();
            if state.terminal_written || state.selected.is_none() {
                return;
            }
            state.terminal_written = true;
            let mut record = self.record(&state, "aborted");
            let object = record.as_object_mut().unwrap();
            object.insert("ts".into(), json!(now_iso()));
            object.insert(
                "duration_ms".into(),
                json!(state.attempt_started.elapsed().as_millis() as u64),
            );
            object.insert("aborted".into(), json!({"reason":reason}));
            record
        };
        self.app.activity.record("requests", record);
    }
}

fn event_error(event: &Value, fallback: &str) -> Value {
    let error = event
        .get("error")
        .or_else(|| event["response"].get("error"));
    let mut result = Map::new();
    if let Some(error) = error.and_then(Value::as_object) {
        for key in ["type", "code", "reason"] {
            if let Some(value) = error.get(key).and_then(Value::as_str)
                && !value.trim().is_empty()
            {
                result.insert(
                    key.into(),
                    json!(value.chars().take(260).collect::<String>()),
                );
            }
        }
    }
    if !result.contains_key("reason") {
        result.insert("reason".into(), json!(fallback));
    }
    Value::Object(result)
}

pub(super) fn gemini_finish_reason(event: &Value) -> Option<&str> {
    event
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|candidate| candidate.get("finishReason").and_then(Value::as_str))
        .find(|reason| !reason.trim().is_empty() && *reason != "FINISH_REASON_UNSPECIFIED")
}

fn gemini_frame_is_meaningful(event: &Value) -> bool {
    let Some(candidates) = event.get("candidates").and_then(Value::as_array) else {
        return false;
    };
    candidates.iter().any(|candidate| {
        let Some(parts) = candidate
            .get("content")
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array)
        else {
            return false;
        };
        parts.iter().any(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
                || [
                    "functionCall",
                    "function_call",
                    "inlineData",
                    "inline_data",
                    "fileData",
                    "file_data",
                    "executableCode",
                    "executable_code",
                    "codeExecutionResult",
                    "code_execution_result",
                ]
                .iter()
                .any(|key| part.get(*key).is_some_and(|value| !value.is_null()))
                || ["thoughtSignature", "thought_signature"].iter().any(|key| {
                    part.get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|signature| !signature.trim().is_empty())
                })
        })
    })
}

fn nested_usage_number(usage: &Map<String, Value>, details: &str, keys: &[&str]) -> Option<f64> {
    let source = usage.get(details).and_then(Value::as_object)?;
    keys.iter()
        .filter_map(|key| source.get(*key).and_then(Value::as_f64))
        .filter(|value| value.is_finite() && *value >= 0.0)
        .fold(None, |best, value| {
            Some(best.map_or(value, |best: f64| best.max(value)))
        })
}

fn usage_number(usage: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .filter_map(|key| usage.get(*key).and_then(Value::as_f64))
        .filter(|value| value.is_finite() && *value >= 0.0)
        .fold(None, |best, value| {
            Some(best.map_or(value, |best: f64| best.max(value)))
        })
}

fn maximum(candidates: &[Option<f64>]) -> Option<f64> {
    candidates.iter().flatten().copied().reduce(f64::max)
}

fn json_number(value: f64) -> Value {
    if value.fract() == 0.0 {
        json!(value as u64)
    } else {
        json!(value)
    }
}

fn usage_summary(usage: &Value) -> Option<Value> {
    let source = usage.as_object()?;
    let input = usage_number(
        source,
        &["input_tokens", "prompt_tokens", "promptTokenCount"],
    );
    let output = usage_number(
        source,
        &["output_tokens", "completion_tokens", "candidatesTokenCount"],
    );
    // Native Messages reports only uncached tokens in input_tokens.
    let input = if source.contains_key("input_tokens") && !source.contains_key("prompt_tokens") {
        input.map(|n| {
            n + usage_number(source, &["cache_read_input_tokens"]).unwrap_or_default()
                + usage_number(source, &["cache_creation_input_tokens"]).unwrap_or_default()
        })
    } else {
        input
    };
    let total = usage_number(source, &["total_tokens", "totalTokenCount"])
        .or_else(|| input.zip(output).map(|(input, output)| input + output));
    let mut read = maximum(&[
        usage_number(
            source,
            &[
                "cache_read_tokens",
                "cache_hit_tokens",
                "cached_tokens",
                "prompt_cache_hit_tokens",
                "cache_read_input_tokens",
            ],
        ),
        nested_usage_number(
            source,
            "prompt_tokens_details",
            &["cached_tokens", "cache_read_tokens", "cache_hit_tokens"],
        ),
        nested_usage_number(
            source,
            "input_tokens_details",
            &["cached_tokens", "cache_read_tokens", "cache_hit_tokens"],
        ),
    ]);
    let mut write = maximum(&[
        usage_number(
            source,
            &[
                "cache_write_tokens",
                "cache_creation_tokens",
                "cache_creation_input_tokens",
            ],
        ),
        nested_usage_number(
            source,
            "prompt_tokens_details",
            &["cache_write_tokens", "cache_creation_tokens"],
        ),
        nested_usage_number(
            source,
            "input_tokens_details",
            &["cache_write_tokens", "cache_creation_tokens"],
        ),
    ]);
    if let Some(input) = input {
        if let Some(value) = read.as_mut() {
            *value = value.min(input);
        }
        if let Some(value) = write.as_mut() {
            *value = value.min(input);
        }
    }
    let mut result = Map::new();
    for (key, value) in [
        ("input_tokens", input),
        ("output_tokens", output),
        ("total_tokens", total),
        ("cache_read_tokens", read),
        ("cache_write_tokens", write),
    ] {
        if let Some(value) = value {
            result.insert(key.into(), json_number(value));
        }
    }
    (!result.is_empty()).then_some(Value::Object(result))
}

fn response_usage(value: &Value) -> Option<Value> {
    value
        .get("usage")
        .or_else(|| value["response"].get("usage"))
        .or_else(|| value.get("usageMetadata"))
        .filter(|usage| usage.is_object())
        .and_then(usage_summary)
}

fn response_types(value: &Value) -> Option<Value> {
    let response = value.get("response").unwrap_or(value);
    let mut types = Vec::new();
    if let Some(output) = response.get("output").and_then(Value::as_array) {
        for item in output {
            if let Some(kind) = item.get("type").and_then(Value::as_str)
                && !types.iter().any(|seen| seen == kind)
            {
                types.push(kind.to_owned());
            }
        }
    }
    if types.is_empty()
        && response
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| !choices.is_empty())
    {
        types.push("chat.completion".into());
    }
    (!types.is_empty()).then(|| json!(types))
}

pub(super) fn attach(response: Response, attempt: Arc<Attempt>) -> Response {
    let mut response = response;
    response.extensions_mut().insert(AttemptExtension(attempt));
    response
}

pub(super) async fn finalize_response(response: Response) -> Response {
    let Some(AttemptExtension(attempt)) = response.extensions().get::<AttemptExtension>() else {
        return response;
    };
    let attempt = attempt.clone();
    if response.status().is_success()
        && response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
    {
        let (mut parts, body) = response.into_parts();
        parts.extensions.remove::<AttemptExtension>();
        let source = body.into_data_stream();
        let guard = StreamGuard {
            attempt: attempt.clone(),
            deferred: parts.extensions.remove::<DeferredAttempt>(),
        };
        let guarded = stream::unfold((source, guard), |(mut source, mut guard)| async move {
            let next = source.next().await;
            if let Some(winner) = guard.deferred.as_ref().and_then(|slot| slot.0.get()) {
                guard.attempt = winner.0.clone();
                guard.deferred = None;
            }
            match next {
                Some(Ok(bytes)) => {
                    guard.attempt.observe_frame(&bytes);
                    Some((Ok::<Bytes, axum::Error>(bytes), (source, guard)))
                }
                Some(Err(error)) => {
                    guard
                        .attempt
                        .finish("failure", Some(json!({"reason":"upstream_stream_error"})));
                    Some((Err(error), (source, guard)))
                }
                None => {
                    guard.attempt.stream_eof();
                    None
                }
            }
        });
        return Response::from_parts(parts, Body::from_stream(guarded));
    }

    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content_type.contains("application/json") || !status.is_success() {
        let (mut parts, body) = response.into_parts();
        parts.extensions.remove::<AttemptExtension>();
        let mut bytes = Vec::new();
        let mut source = body.into_data_stream();
        while let Some(frame) = source.next().await {
            match frame {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(_) => {
                    attempt.finish(
                        "failure",
                        Some(json!({"reason":"upstream_response_body_error", "status_code":status.as_u16()})),
                    );
                    return Response::from_parts(parts, Body::empty());
                }
            }
        }
        if status.is_success() {
            let parsed = serde_json::from_slice::<Value>(&bytes).ok();
            if let Some(usage) = parsed.as_ref().and_then(response_usage) {
                attempt.state.lock().unwrap().last_usage = Some(usage);
            }
            let record = {
                let mut state = attempt.state.lock().unwrap();
                if state.terminal_written || state.selected.is_none() {
                    None
                } else {
                    state.terminal_written = true;
                    let mut record = attempt.finish_record(&state, "success", None);
                    if let Some(types) = parsed.as_ref().and_then(response_types) {
                        record["response_types"] = types;
                    }
                    Some(record)
                }
            };
            if let Some(record) = record {
                attempt.app.activity.record("requests", record);
            }
        } else {
            attempt.http_failure(status.as_u16(), &bytes);
        }
        return Response::from_parts(parts, Body::from(bytes));
    }

    if status.is_success() {
        attempt.finish("success", None);
    } else {
        attempt.finish(
            "failure",
            Some(json!({"reason":"upstream-status", "status_code":status.as_u16()})),
        );
    }
    response
}

struct StreamGuard {
    attempt: Arc<Attempt>,
    deferred: Option<DeferredAttempt>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.attempt.abort("client_disconnect");
    }
}

#[cfg(test)]
mod tests {
    use super::super::trace_details::trace_response_summary;
    use super::{
        Spec, gemini_finish_reason, gemini_frame_is_meaningful, response_usage, usage_summary,
    };
    use serde_json::{Map, json};

    #[test]
    fn messages_cache_is_separate_from_uncached_input() {
        let summary = usage_summary(&json!({"input_tokens":4,"cache_read_input_tokens":185800,"cache_creation_input_tokens":3600,"output_tokens":7})).unwrap();
        assert_eq!(
            summary,
            json!({"input_tokens":189404,"cache_read_tokens":185800,"cache_write_tokens":3600,"output_tokens":7,"total_tokens":189411})
        );
    }

    #[test]
    fn cache_usage_uses_every_original_spelling_and_bounds_the_share() {
        let warm = usage_summary(&json!({
            "prompt_tokens": 20_000,
            "completion_tokens": 120,
            "prompt_tokens_details": {"cached_tokens": 18_000},
            "cache_read_input_tokens": 0
        }))
        .unwrap();
        assert_eq!(warm["cache_read_tokens"], 18_000);
        assert!(warm.get("cache_write_tokens").is_none());

        let written = usage_summary(&json!({
            "input_tokens": 9_000,
            "output_tokens": 40,
            "cache_creation_input_tokens": 8_216
        }))
        .unwrap();
        assert_eq!(written["cache_write_tokens"], 8_216);

        let bounded = usage_summary(&json!({
            "prompt_tokens": 800,
            "completion_tokens": 10,
            "prompt_cache_hit_tokens": 5_000
        }))
        .unwrap();
        assert_eq!(bounded["cache_read_tokens"], 800);
    }

    #[test]
    fn response_summary_is_marked_as_a_trace_payload() {
        assert_eq!(
            trace_response_summary(&json!({"output": []})),
            json!({"tool_calls": {"count": 0, "types": [], "names": [], "calls": [], "truncated": false}})
        );
    }

    #[test]
    fn gemini_usage_and_stream_frames_match_the_public_wire() {
        let usage = response_usage(&json!({
            "candidates": [],
            "usageMetadata": {
                "promptTokenCount": 20,
                "candidatesTokenCount": 7,
                "totalTokenCount": 27
            }
        }))
        .unwrap();
        assert_eq!(
            usage,
            json!({"input_tokens": 20, "output_tokens": 7, "total_tokens": 27})
        );

        let text = json!({"candidates": [{"content": {"parts": [{"text": "hello"}]}}]});
        assert!(gemini_frame_is_meaningful(&text));
        assert!(gemini_frame_is_meaningful(&json!({
            "candidates": [{"content": {"parts": [{"functionCall": {"name": "lookup", "args": {}}}]}}]
        })));
        assert!(gemini_frame_is_meaningful(&json!({
            "candidates": [{"content": {"parts": [{"inlineData": {"mimeType": "image/png", "data": "AA=="}}]}}]
        })));
        assert!(!gemini_frame_is_meaningful(&json!({
            "candidates": [{"content": {"parts": [{"text": "  "}]}}],
            "usageMetadata": {"totalTokenCount": 3}
        })));
        assert_eq!(
            gemini_finish_reason(&json!({"candidates": [{"finishReason": "STOP"}]})),
            Some("STOP")
        );
        assert_eq!(
            gemini_finish_reason(&json!({
                "candidates": [{"finishReason": "FINISH_REASON_UNSPECIFIED"}]
            })),
            None
        );
    }

    #[test]
    fn gemini_spec_uses_the_installed_log_field_contract() {
        let body = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "tools": [
                {"function_declarations": [{"name": "lookup", "parameters": {}}]},
                {"google_search": {}}
            ]
        });

        let unary = Spec::new_gemini(
            &body,
            "ResolvedModel",
            "/v1beta/models/UnknownModel:generateContent",
        );
        assert_eq!(unary.model, "ResolvedModel");
        assert_eq!(unary.call_type, "agenerate_content");
        assert_eq!(unary.client_surface, "responses");
        assert!(!unary.stream);
        assert_eq!(unary.tool_count, 2);
        assert_eq!(unary.top_level_tool_count, 2);
        assert_eq!(unary.additional_tools_count, 0);
        assert_eq!(unary.tool_origins, json!(["top_level"]));
        assert_eq!(unary.tool_types, json!([]));
        assert_eq!(unary.tool_names, json!([]));

        let stream = Spec::new_gemini(
            &body,
            "ResolvedModel",
            "/models/UnknownModel:streamGenerateContent",
        );
        assert_eq!(stream.call_type, "agenerate_content_stream");
        assert_eq!(stream.client_surface, "responses");
        assert!(stream.stream);

        let flagged = Spec::new_gemini(
            &json!({"contents": [], "stream": true}),
            "ResolvedModel",
            "/v1beta/models/ResolvedModel:generateContent",
        );
        assert_eq!(flagged.call_type, "agenerate_content");
        assert!(flagged.stream);
        assert_eq!(flagged.tool_count, 0);
    }

    #[test]
    fn upstream_output_timing_uses_only_generated_deltas() {
        use super::UpstreamOutputTiming;
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut timing = UpstreamOutputTiming::default();
        timing.observe(
            b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            start,
        );
        assert!(timing.first.is_none());

        timing.observe(
            b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
            start + Duration::from_millis(100),
        );
        timing.observe(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":null}]}\n\n",
            start + Duration::from_millis(800),
        );
        timing.observe(
            b"data: {\"choices\":[],\"usage\":{\"completion_tokens\":8}}\n\ndata: [DONE]\n\n",
            start + Duration::from_millis(900),
        );
        let mut record = Map::new();
        timing.insert_measurement(&mut record, start);
        assert_eq!(record["token_generation_start_ms"], json!(100));
        assert_eq!(record["token_generation_end_ms"], json!(800));
    }

    #[test]
    fn upstream_output_timing_accepts_split_frames_and_protocol_deltas() {
        use super::UpstreamOutputTiming;
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut timing = UpstreamOutputTiming::default();
        timing.observe(
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_",
            start,
        );
        assert!(timing.first.is_none());
        timing.observe(
            b"text.delta\",\"delta\":\"hi\"}\n\n",
            start + Duration::from_millis(200),
        );
        timing.observe(
            b"data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"why\"}}\n\n",
            start + Duration::from_millis(500),
        );
        timing.observe(
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0}]}}]}\n\n",
            start + Duration::from_millis(700),
        );
        let mut record = Map::new();
        timing.insert_measurement(&mut record, start);
        assert_eq!(record["token_generation_start_ms"], json!(200));
        assert_eq!(record["token_generation_end_ms"], json!(700));
    }
}
