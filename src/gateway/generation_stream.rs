//! Final-wire SSE adaptation for gateway-owned media generation tools.
//!
//! The request side adds three helper functions to the client request. This
//! layer hides the model's calls to those helpers, performs the gateway's
//! one-shot manual follow-up, and returns the resulting text or client-owned
//! tool calls in the client's original protocol.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Once};

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::generation_requests::{
    FollowupPlan, GenerationCall, MediaRoutes, Protocol, build_followup, is_owned,
};
use super::generation_wires::{
    FollowupAnswer, RouteSet, StreamFeed, WireCall, WireProtocol, WireStream,
};

/// Future returned by the caller's internal follow-up dispatcher.
pub(crate) type FollowupFuture =
    Pin<Box<dyn Future<Output = Result<Value, FollowupFailure>> + Send>>;

/// Dispatches one already-built internal follow-up request and returns the
/// decoded upstream JSON response.
pub(crate) type FollowupDispatch = Arc<dyn Fn(Value) -> FollowupFuture + Send + Sync>;

/// Releases the original request's concurrency slot. The wrapper guarantees
/// this is called at most once, immediately before a follow-up is prepared.
pub(crate) type ReleaseSlot = Arc<dyn Fn() + Send + Sync>;

/// A failed internal follow-up. `error` is the wire-level error object when
/// one can be extracted from the response body.
#[derive(Clone, Debug)]
pub(crate) struct FollowupFailure {
    pub status: StatusCode,
    pub error: Value,
}

impl FollowupFailure {
    pub(crate) fn new(status: StatusCode, body: Value) -> Self {
        let error = body
            .get("error")
            .filter(|error| !error.is_null())
            .cloned()
            .unwrap_or_else(|| {
                if body.is_object() && body.get("message").is_some() {
                    body.clone()
                } else if let Some(text) = body.as_str().filter(|text| !text.trim().is_empty()) {
                    json!({"type":"api_error","message":text.trim()})
                } else {
                    json!({
                        "type":"api_error",
                        "code":"generation_followup_failed",
                        "message":format!("Generation follow-up failed with HTTP {status}"),
                    })
                }
            });
        Self { status, error }
    }

    pub(crate) fn message(status: StatusCode, message: impl Into<String>) -> Self {
        let message = message.into();
        let error = json!({
            "type":"api_error",
            "code":"generation_followup_failed",
            "message":message,
        });
        Self { status, error }
    }

    /// LiteLLM exposes an invalid internal follow-up response as an internal
    /// server error, while Anthropic clients receive its `api_error` spelling.
    pub(crate) fn error_for(&self, protocol: Protocol) -> Value {
        let mut error = self.error.clone();
        if self.status != StatusCode::INTERNAL_SERVER_ERROR {
            return error;
        }
        let Some(object) = error.as_object_mut() else {
            return error;
        };
        let current = object.get("type").and_then(Value::as_str);
        if current.is_none_or(|kind| matches!(kind, "api_error" | "internal_server_error")) {
            object.insert(
                "type".into(),
                if protocol == Protocol::Messages {
                    "api_error"
                } else {
                    "internal_server_error"
                }
                .into(),
            );
        }
        error
    }
}

enum FollowupOutcome {
    Text(String),
    Payload(Value),
}

fn wire_protocol(protocol: Protocol) -> WireProtocol {
    protocol.into()
}

fn client_wire(protocol: Protocol) -> crate::wire::Wire {
    match protocol {
        Protocol::Responses => crate::wire::Wire::Responses,
        Protocol::Messages => crate::wire::Wire::Messages,
        Protocol::Chat | Protocol::Gemini => crate::wire::Wire::Chat,
    }
}

async fn perform_followup(
    calls: Vec<WireCall>,
    routes: &MediaRoutes,
    request: &Value,
    protocol: Protocol,
    followup: &FollowupDispatch,
    release_once: &Once,
    release_slot: &ReleaseSlot,
) -> Result<FollowupOutcome, FollowupFailure> {
    release_once.call_once(|| release_slot());
    let calls: Vec<GenerationCall> = calls.into_iter().map(Into::into).collect();
    let plan = build_followup(&calls, routes, request, protocol)
        .map_err(|error| FollowupFailure::message(StatusCode::BAD_GATEWAY, error.to_string()))?;
    match plan {
        FollowupPlan::Manual(text) => Ok(FollowupOutcome::Text(text)),
        FollowupPlan::Request(plan) => {
            let mut payload = followup(plan.body).await?;
            if protocol == Protocol::Responses {
                super::generation_restore::Restoration::from_request(request)
                    .restore_response(&mut payload);
            }
            Ok(FollowupOutcome::Payload(payload))
        }
    }
}

fn wire_answer(outcome: FollowupOutcome) -> FollowupAnswer {
    match outcome {
        FollowupOutcome::Text(text) => FollowupAnswer::Text(text),
        FollowupOutcome::Payload(value) => FollowupAnswer::Payload(value),
    }
}

fn failure_bytes(
    protocol: Protocol,
    response_id: Option<&str>,
    failure: &FollowupFailure,
) -> Bytes {
    super::stream::terminal(
        client_wire(protocol),
        failure.error_for(protocol),
        response_id,
    )
}

fn encode_event(protocol: Protocol, fallback_event: Option<&str>, event: &Value) -> Bytes {
    let data = serde_json::to_string(event).expect("JSON value always serializes");
    let event_name = event
        .get("type")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or(fallback_event);
    match protocol {
        Protocol::Responses | Protocol::Messages if event_name.is_some() => format!(
            "event: {}\ndata: {data}\n\n",
            event_name.expect("guarded by is_some")
        )
        .into(),
        Protocol::Gemini => format!("data: {data}\n\n").into(),
        _ => format!("data: {data}\n\n").into(),
    }
}

struct EventBundle {
    events: Vec<Value>,
    event_name: Option<String>,
}

fn parse_event_bundle(frame: &[u8]) -> Option<EventBundle> {
    let text = std::str::from_utf8(frame).ok()?;
    let event_name = text.lines().find_map(|line| {
        line.strip_prefix("event:")
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    });
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let parsed: Value = serde_json::from_str(data).ok()?;
    let events = match parsed {
        Value::Array(items) if items.iter().all(Value::is_object) => items,
        value @ Value::Object(_) => vec![value],
        _ => return None,
    };
    if events.is_empty() {
        return None;
    }
    Some(EventBundle { events, event_name })
}

fn sse_separator(bytes: &[u8]) -> Option<(usize, usize)> {
    let lf = bytes
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|p| (p, 2));
    let crlf = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|p| (p, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn take_frames(buffer: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut start = 0usize;
    while let Some((len, separator)) = sse_separator(&buffer[start..]) {
        let end = start + len;
        let next = end + separator;
        frames.push(buffer[start..next].to_vec());
        start = next;
    }
    if start > 0 {
        buffer.drain(..start);
    }
    frames
}

struct ResponsesPending {
    event: Value,
    response: Value,
    kept: Vec<Value>,
    last_sequence: i64,
}

impl ResponsesPending {
    fn finish(self, outcome: FollowupOutcome) -> Vec<Value> {
        let followup_response = match outcome {
            FollowupOutcome::Text(text) => json!({
                "output": [{
                    "type": "message",
                    "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
                    "role": "assistant",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": text,
                        "annotations": [],
                    }],
                }]
            }),
            FollowupOutcome::Payload(payload) => payload,
        };
        let followup_output = followup_response
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut updated = self.response;
        let mut output = self.kept.clone();
        output.extend(followup_output);
        if let Some(object) = updated.as_object_mut() {
            object.insert("output".into(), Value::Array(output));
            for key in ["status", "error", "incomplete_details"] {
                if let Some(value) = followup_response.get(key) {
                    object.insert(key.into(), value.clone());
                }
            }
        }

        let mut tail = updated.clone();
        if let Some(object) = tail.as_object_mut() {
            let existing = object
                .get("output")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            object.insert(
                "output".into(),
                Value::Array(existing.into_iter().skip(self.kept.len()).collect()),
            );
        }

        let mut sequence = self.last_sequence;
        let mut emitted = Vec::new();
        for mut event in super::web_search_native::external_web_search_bridge_stream(tail) {
            if matches!(
                event.get("type").and_then(Value::as_str),
                Some("response.created" | "response.completed")
            ) {
                continue;
            }
            sequence += 1;
            event["sequence_number"] = json!(sequence);
            if let Some(index) = event.get("output_index").and_then(Value::as_i64) {
                event["output_index"] = json!(index + self.kept.len() as i64);
            }
            emitted.push(event);
        }
        sequence += 1;
        let status = updated
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed")
            .to_owned();
        let mut terminal = self.event;
        terminal["response"] = updated;
        terminal["type"] = Value::String(format!("response.{status}"));
        terminal["sequence_number"] = json!(sequence);
        emitted.push(terminal);
        emitted
    }
}

enum ResponsesFeed {
    Events(Vec<Value>),
    Followup {
        calls: Vec<GenerationCall>,
        pending: ResponsesPending,
    },
}

struct ResponsesAdapter {
    routes: MediaRoutes,
    hidden: BTreeSet<i64>,
    hidden_ids: HashSet<String>,
    sequence: i64,
    response_id: Option<String>,
}

impl ResponsesAdapter {
    fn new(routes: MediaRoutes) -> Self {
        Self {
            routes,
            hidden: BTreeSet::new(),
            hidden_ids: HashSet::new(),
            sequence: 0,
            response_id: None,
        }
    }

    fn note_response_id(&mut self, event: &Value) {
        if let Some(id) = event
            .get("response")
            .and_then(|response| response.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.response_id = Some(id.to_owned());
        }
    }

    fn feed(&mut self, event: Value) -> ResponsesFeed {
        self.note_response_id(&event);
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let index = event.get("output_index").and_then(Value::as_i64);
        let item = event.get("item");

        if matches!(
            kind.as_str(),
            "response.output_item.added" | "response.output_item.done"
        ) && item.is_some_and(|item| is_owned(item, &self.routes))
        {
            if let Some(index) = index {
                self.hidden.insert(index);
            }
            if let Some(id) = item
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                self.hidden_ids.insert(id.to_owned());
            }
            return ResponsesFeed::Events(Vec::new());
        }

        if index.is_some_and(|index| self.hidden.contains(&index))
            || event
                .get("item_id")
                .and_then(Value::as_str)
                .is_some_and(|id| self.hidden_ids.contains(id))
        {
            return ResponsesFeed::Events(Vec::new());
        }

        let response = event.get("response").cloned().unwrap_or(Value::Null);
        let output = response
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if matches!(
            kind.as_str(),
            "response.completed" | "response.failed" | "response.incomplete"
        ) && output.iter().any(|item| is_owned(item, &self.routes))
        {
            let kept = output
                .iter()
                .filter(|item| !is_owned(item, &self.routes))
                .cloned()
                .collect::<Vec<_>>();
            if kind == "response.completed"
                && response.get("status").and_then(Value::as_str) == Some("completed")
            {
                let calls = output
                    .iter()
                    .filter(|item| is_owned(item, &self.routes))
                    .filter_map(GenerationCall::from_value)
                    .collect::<Vec<_>>();
                if !calls.is_empty() {
                    return ResponsesFeed::Followup {
                        calls,
                        pending: ResponsesPending {
                            event,
                            response,
                            kept,
                            last_sequence: self.sequence,
                        },
                    };
                }
            }

            let mut updated = response;
            if let Some(object) = updated.as_object_mut() {
                object.insert("output".into(), Value::Array(kept));
            }
            let status = updated
                .get("status")
                .and_then(Value::as_str)
                .filter(|status| !status.is_empty())
                .or_else(|| match kind.as_str() {
                    "response.failed" => Some("failed"),
                    "response.incomplete" => Some("incomplete"),
                    _ => Some("completed"),
                })
                .unwrap_or("completed")
                .to_owned();
            let mut terminal = event;
            terminal["response"] = updated;
            terminal["type"] = Value::String(format!("response.{status}"));
            terminal["sequence_number"] = json!(self.sequence + 1);
            return ResponsesFeed::Events(vec![terminal]);
        }

        if let Some(sequence) = event.get("sequence_number").and_then(Value::as_i64) {
            self.sequence = sequence;
        }
        if !self.hidden.is_empty()
            && let Some(index) = index
        {
            let adjusted = index - self.hidden.range(..index).count() as i64;
            if adjusted != index {
                let mut adapted = event;
                adapted["output_index"] = json!(adjusted);
                return ResponsesFeed::Events(vec![adapted]);
            }
        }
        ResponsesFeed::Events(vec![event])
    }
}

/// Wrap a final client-wire SSE body with the media-tool lifecycle.
///
/// `body` is the body after wire conversion, response sanitization and
/// accounting have finished. The returned body preserves non-generation
/// frames byte-for-byte whenever no index, text or terminal rewrite is needed.
pub(crate) fn wrap_stream_body(
    body: Body,
    protocol: Protocol,
    routes: MediaRoutes,
    request: Value,
    followup: FollowupDispatch,
    release_slot: ReleaseSlot,
) -> Body {
    let release_once = Once::new();
    let route_set: RouteSet = (&routes).into();
    let mut wire_stream = (protocol != Protocol::Responses)
        .then(|| WireStream::new(wire_protocol(protocol), &route_set));
    let mut responses =
        (protocol == Protocol::Responses).then(|| ResponsesAdapter::new(routes.clone()));
    let mut restorer = (protocol == Protocol::Responses)
        .then(|| super::generation_restore::StreamRestorer::new(&request));
    let mut source = body.into_data_stream();
    let output = async_stream::stream! {
        let mut pending = Vec::<u8>::new();
        loop {
            let next = source.next().await;
            if let Some(chunk) = next {
                match chunk {
                    Ok(bytes) => pending.extend_from_slice(&bytes),
                    Err(error) => {
                        yield Err::<Bytes, axum::Error>(error);
                        return;
                    }
                }
            } else if pending.is_empty() {
                break;
            } else {
                let raw = std::mem::take(&mut pending);
                // The EOF tail cannot await a followup correctly without a
                // complete SSE terminator; forward it losslessly.
                // This branch is only reached when the upstream omitted the
                // final separator.
                yield Ok(raw.into());
                break;
            }

            let frames = take_frames(&mut pending);
            let mut queue = VecDeque::from(frames);
            while let Some(raw) = queue.pop_front() {
                let Some(bundle) = parse_event_bundle(&raw) else {
                    yield Ok::<Bytes, axum::Error>(raw.into());
                    continue;
                };
                let original_event = bundle.events.first().cloned();
                let original_event_name = bundle.event_name.as_deref();
                let single = bundle.events.len() == 1;

                if protocol == Protocol::Responses {
                    let adapter = responses.as_mut().expect("responses adapter exists");
                    let mut emitted = Vec::<Value>::new();
                    let mut stop = false;
                    for mut event in bundle.events {
                        if let Some(restorer) = restorer.as_mut()
                            && !restorer.normalize_event(&mut event)
                        {
                            continue;
                        }
                        match adapter.feed(event) {
                            ResponsesFeed::Events(events) => emitted.extend(events),
                            ResponsesFeed::Followup { calls, pending } => {
                                match perform_followup(
                                    calls.into_iter().map(WireCall::from).collect(),
                                    &routes,
                                    &request,
                                    protocol,
                                    &followup,
                                    &release_once,
                                    &release_slot,
                                )
                                .await
                                {
                                    Ok(outcome) => emitted.extend(pending.finish(outcome)),
                                    Err(failure) => {
                                        yield Ok::<Bytes, axum::Error>(failure_bytes(
                                            protocol,
                                            adapter.response_id.as_deref(),
                                            &failure,
                                        ));
                                        return;
                                    }
                                }
                                stop = true;
                            }
                        }
                    }
                    if single
                        && emitted.len() == 1
                        && original_event.as_ref() == emitted.first()
                    {
                        yield Ok::<Bytes, axum::Error>(raw.into());
                    } else {
                        for event in emitted {
                            yield Ok::<Bytes, axum::Error>(encode_event(
                                protocol,
                                original_event_name,
                                &event,
                            ));
                        }
                    }
                    if stop {
                        return;
                    }
                    continue;
                }

                let adapter = wire_stream
                    .as_mut()
                    .expect("non-responses wire adapter exists");
                let mut emitted = Vec::<Value>::new();
                for event in bundle.events {
                    if !adapter.matches(&event) {
                        emitted.push(event);
                        continue;
                    }
                    match adapter.feed(event) {
                        StreamFeed::Events(events) => emitted.extend(events),
                        StreamFeed::Followup { calls, pending } => {
                            let answer = match perform_followup(
                                calls,
                                &routes,
                                &request,
                                protocol,
                                &followup,
                                &release_once,
                                &release_slot,
                            )
                            .await
                            {
                                Ok(outcome) => wire_answer(outcome),
                                Err(failure) => {
                                    yield Ok::<Bytes, axum::Error>(failure_bytes(
                                        protocol, None, &failure,
                                    ));
                                    return;
                                }
                            };
                            match pending.finish(answer) {
                                Ok(events) => emitted.extend(events),
                                Err(error) => {
                                    let failure = FollowupFailure::message(
                                        StatusCode::BAD_GATEWAY,
                                        error.to_string(),
                                    );
                                    yield Ok::<Bytes, axum::Error>(failure_bytes(
                                        protocol, None, &failure,
                                    ));
                                    return;
                                }
                            }
                        }
                    }
                }
                if single
                    && emitted.len() == 1
                    && original_event.as_ref() == emitted.first()
                {
                    yield Ok::<Bytes, axum::Error>(raw.into());
                } else {
                    for event in emitted {
                        yield Ok::<Bytes, axum::Error>(encode_event(
                            protocol,
                            original_event_name,
                            &event,
                        ));
                    }
                }
            }
        }
    };
    Body::from_stream(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn routes() -> MediaRoutes {
        MediaRoutes {
            image: vec!["image-model".into()],
            video: vec!["video-model".into()],
            audio: vec!["audio-model".into()],
            ..Default::default()
        }
    }

    fn body_from_chunks(chunks: Vec<Vec<u8>>) -> Body {
        Body::from_stream(stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok::<Bytes, axum::Error>(Bytes::from(chunk))),
        ))
    }

    async fn collected(body: Body) -> String {
        let bytes = axum::body::to_bytes(body, 4 * 1024 * 1024).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn unused_followup(called: Arc<AtomicUsize>) -> FollowupDispatch {
        Arc::new(move |_body| {
            called.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(FollowupFailure::message(
                    StatusCode::BAD_GATEWAY,
                    "unexpected followup",
                ))
            })
        })
    }

    #[test]
    fn internal_followup_errors_follow_client_protocol() {
        let failure = FollowupFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":{"message":"invalid JSON","type":"internal_server_error"}}),
        );

        let chat =
            String::from_utf8(failure_bytes(Protocol::Chat, None, &failure).to_vec()).unwrap();
        let chat: Value = serde_json::from_str(chat.trim_start_matches("data: ").trim()).unwrap();
        assert_eq!(chat["error"]["type"], "internal_server_error");

        let messages =
            String::from_utf8(failure_bytes(Protocol::Messages, None, &failure).to_vec()).unwrap();
        let messages: Value = serde_json::from_str(
            messages
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(messages["type"], "error");
        assert_eq!(messages["error"]["type"], "api_error");

        let responses = failure.error_for(Protocol::Responses);
        assert_eq!(responses["type"], "internal_server_error");

        let rate_limit = FollowupFailure::new(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error":{"message":"slow down","type":"rate_limit_error"}}),
        );
        assert_eq!(
            rate_limit.error_for(Protocol::Messages)["type"],
            "rate_limit_error"
        );
    }

    #[tokio::test]
    async fn chat_followup_releases_slot_and_keeps_later_usage_and_done() {
        let first = json!({
            "choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "type": "function",
                "function": {"name": "image_generation", "arguments": "{"},
            }]}}]
        });
        let finish = json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}]
        });
        let usage = json!({
            "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2}
        });
        let full = format!("data: {first}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
        let split = vec![
            full.as_bytes()[..17].to_vec(),
            full.as_bytes()[17..89].to_vec(),
            full.as_bytes()[89..].to_vec(),
        ];
        let released = Arc::new(AtomicUsize::new(0));
        let release_counter = released.clone();
        let followup_called = Arc::new(AtomicUsize::new(0));
        let request = json!({
            "model": "chat",
            "messages": [{"role": "user", "content": "make media"}],
            "tools": [{"type": "function", "function": {"name": "image_generation"}}],
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(split),
            Protocol::Chat,
            routes(),
            request,
            unused_followup(followup_called.clone()),
            Arc::new(move || {
                release_counter.fetch_add(1, Ordering::SeqCst);
            }),
        ))
        .await;

        assert_eq!(released.load(Ordering::SeqCst), 1);
        assert_eq!(followup_called.load(Ordering::SeqCst), 0);
        assert!(!output.contains("image_generation"));
        assert!(output.contains("Image model IDs: image-model"));
        assert!(output.contains("\"finish_reason\":\"stop\""));
        assert!(output.contains("\"prompt_tokens\":1"));
        assert!(output.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn chat_followup_returns_client_tool_and_releases_before_dispatch() {
        let first = json!({
            "choices": [{"delta": {"content":"thinking", "tool_calls":[{
                "index": 0,
                "type": "function",
                "function": {"name": "image_generation", "arguments": "{}"},
            }]}}]
        });
        let finish = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
        let full = format!("data: {first}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        let released = Arc::new(AtomicUsize::new(0));
        let release_counter = released.clone();
        let callback_released = released.clone();
        let callback: FollowupDispatch = Arc::new(move |body| {
            let callback_released = callback_released.clone();
            Box::pin(async move {
                assert_eq!(callback_released.load(Ordering::SeqCst), 1);
                assert_eq!(body["tools"].as_array().unwrap().len(), 1);
                assert_eq!(body["tools"][0]["function"]["name"], "read_docs");
                assert_eq!(body["messages"].as_array().unwrap().len(), 3);
                assert!(
                    body["messages"][2]["content"]
                        .as_str()
                        .unwrap()
                        .contains("Image model IDs: image-model")
                );
                Ok(json!({
                    "choices":[{"message":{
                        "role":"assistant",
                        "content":"continue",
                        "tool_calls":[{
                            "id":"client_call",
                            "type":"function",
                            "function":{"name":"read_docs","arguments":"{}"}
                        }]
                    }}]
                }))
            })
        });
        let request = json!({
            "model":"chat",
            "messages":[{"role":"user","content":"make media"}],
            "tools":[
                {"type":"function","function":{"name":"read_docs"}},
                {"type":"function","function":{"name":"image_generation"}}
            ],
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(vec![full.into_bytes()]),
            Protocol::Chat,
            routes(),
            request,
            callback,
            Arc::new(move || {
                release_counter.fetch_add(1, Ordering::SeqCst);
            }),
        ))
        .await;
        assert_eq!(released.load(Ordering::SeqCst), 1);
        assert!(!output.contains("image_generation"));
        assert!(output.contains("read_docs"));
        assert!(output.contains("client_call"));
        assert!(output.contains("\"finish_reason\":\"tool_calls\""));
        assert!(output.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn messages_hides_owned_block_reindexes_and_continues_after_followup() {
        let started = json!({"type":"message_start","message":{"id":"m1","content":[]}});
        let text = json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}});
        let text_delta = json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}});
        let hidden = json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool1","name":"video_generation","input":{}}});
        let hidden_stop = json!({"type":"content_block_stop","index":1});
        let finish = json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}});
        let tail = json!({"type":"message_stop"});
        let full = [started, text, text_delta, hidden, hidden_stop, finish, tail]
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap();
                format!("event: {kind}\ndata: {event}\n\n")
            })
            .collect::<String>();
        let chunks = full
            .as_bytes()
            .chunks(31)
            .map(|chunk| chunk.to_vec())
            .collect();
        let released = Arc::new(AtomicUsize::new(0));
        let release_counter = released.clone();
        let request = json!({
            "model": "chat",
            "messages": [{"role": "user", "content": "make video"}],
            "tools": [{"name": "video_generation"}],
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(chunks),
            Protocol::Messages,
            routes(),
            request,
            unused_followup(Arc::new(AtomicUsize::new(0))),
            Arc::new(move || {
                release_counter.fetch_add(1, Ordering::SeqCst);
            }),
        ))
        .await;
        assert_eq!(released.load(Ordering::SeqCst), 1);
        assert!(!output.contains("video_generation"));
        assert!(output.contains("Video model IDs: video-model"));
        assert!(output.contains("\"stop_reason\":\"end_turn\""));
        let events = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        assert!(events.iter().any(|event| {
            event["type"] == "content_block_delta"
                && event["index"] == 0
                && event["delta"]["text"] == "hi"
        }));
        assert!(events.iter().any(|event| event["type"] == "message_stop"));
    }

    #[tokio::test]
    async fn responses_hides_owned_events_and_merges_followup_terminal() {
        let added = json!({
            "type":"response.output_item.added",
            "output_index":1,
            "item":{"id":"fc_owned","type":"function_call","call_id":"call_owned","name":"audio_generation","arguments":""}
        });
        let hidden_delta = json!({
            "type":"response.function_call_arguments.delta",
            "output_index":1,
            "item_id":"fc_owned",
            "delta":"{}"
        });
        let visible = json!({
            "type":"response.output_item.added",
            "output_index":2,
            "item":{"id":"msg_visible","type":"message","status":"in_progress","role":"assistant","content":[]}
        });
        let completed = json!({
            "type":"response.completed",
            "sequence_number":9,
            "response":{
                "id":"resp_1",
                "status":"completed",
                "output":[
                    {"id":"fc_owned","type":"function_call","call_id":"call_owned","name":"audio_generation","arguments":"{}"},
                    {"id":"msg_visible","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"kept","annotations":[]}]}
                ]
            }
        });
        let full = [added, hidden_delta, visible, completed]
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap();
                format!("event: {kind}\ndata: {event}\n\n")
            })
            .collect::<String>();
        let chunks = full
            .as_bytes()
            .chunks(23)
            .map(|chunk| chunk.to_vec())
            .collect();
        let released = Arc::new(AtomicUsize::new(0));
        let release_counter = released.clone();
        let request = json!({
            "model":"chat",
            "input":"make audio",
            "tools":[{"type":"function","name":"audio_generation"}],
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(chunks),
            Protocol::Responses,
            routes(),
            request,
            unused_followup(Arc::new(AtomicUsize::new(0))),
            Arc::new(move || {
                release_counter.fetch_add(1, Ordering::SeqCst);
            }),
        ))
        .await;
        assert_eq!(released.load(Ordering::SeqCst), 1);
        assert!(!output.contains("audio_generation"));
        assert!(!output.contains("fc_owned"));
        assert!(output.contains("Audio model IDs: audio-model"));
        assert!(output.contains("kept"));
        let events = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        assert_eq!(events.last().unwrap()["type"], "response.completed");
        assert_eq!(
            events.last().unwrap()["response"]["output"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn responses_followup_tail_events_use_kept_output_offset() {
        let visible = json!({
            "type":"response.output_item.added",
            "sequence_number":1,
            "output_index":0,
            "item":{"id":"msg_visible","type":"message","status":"in_progress","role":"assistant","content":[]}
        });
        let owned = json!({
            "type":"response.output_item.done",
            "sequence_number":2,
            "output_index":1,
            "item":{"id":"fc_owned","type":"function_call","call_id":"owned","name":"video_generation","arguments":"{}"}
        });
        let completed = json!({
            "type":"response.completed",
            "sequence_number":9,
            "response":{
                "id":"resp_payload",
                "status":"completed",
                "output":[
                    {"id":"msg_visible","type":"message","status":"completed","role":"assistant","content":[]},
                    {"id":"fc_owned","type":"function_call","call_id":"owned","name":"video_generation","arguments":"{}"}
                ]
            }
        });
        let full = [visible, owned, completed]
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap();
                format!("event: {kind}\ndata: {event}\n\n")
            })
            .collect::<String>();
        let callback: FollowupDispatch = Arc::new(|body| {
            Box::pin(async move {
                assert_eq!(body["tools"].as_array().unwrap().len(), 1);
                assert_eq!(body["tools"][0]["name"], "read_docs");
                Ok(json!({
                    "status":"completed",
                    "output":[{
                        "id":"fc_client",
                        "type":"function_call",
                        "call_id":"client",
                        "name":"read_docs",
                        "arguments":"{}"
                    }]
                }))
            })
        });
        let request = json!({
            "model":"chat",
            "input":"make video",
            "tools":[
                {"type":"function","name":"video_generation"},
                {"type":"function","name":"read_docs"}
            ],
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(vec![full.into_bytes()]),
            Protocol::Responses,
            routes(),
            request,
            callback,
            Arc::new(|| {}),
        ))
        .await;
        assert!(!output.contains("video_generation"));
        assert!(!output.contains("fc_owned"));
        assert!(output.contains("fc_client"));
        let events = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        let tail = events
            .iter()
            .find(|event| {
                event["type"] == "response.output_item.added" && event["item"]["id"] == "fc_client"
            })
            .expect("tail added event");
        assert_eq!(tail["output_index"], 1);
        assert_eq!(tail["sequence_number"], 2);
        let terminal = events.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["output"].as_array().unwrap().len(), 2);
        assert_eq!(terminal["response"]["output"][1]["id"], "fc_client");
        assert!(
            terminal["sequence_number"].as_i64().unwrap()
                > tail["sequence_number"].as_i64().unwrap()
        );
    }

    #[tokio::test]
    async fn responses_followup_restores_codex_custom_and_search_items() {
        let owned = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_restore",
                "status":"completed",
                "output":[{
                    "type":"function_call",
                    "id":"fc_owned",
                    "call_id":"guide",
                    "name":"image_generation",
                    "arguments":"{}"
                }]
            }
        });
        let full = format!("event: response.completed\ndata: {owned}\n\n");
        let request = json!({
            "model":"Chat",
            "input":[
                {
                    "type":"additional_tools",
                    "tools":[
                        {
                            "type":"namespace",
                            "name":"functions",
                            "tools":[{"type":"custom","name":"exec"}]
                        },
                        {"type":"tool_search","execution":"client"}
                    ]
                },
                {"role":"user","content":"animate"}
            ]
        });
        let callback: FollowupDispatch = Arc::new(|_| {
            Box::pin(async {
                Ok(json!({
                    "status":"completed",
                    "output":[
                        {
                            "type":"function_call",
                            "id":"fc_run",
                            "name":"exec",
                            "call_id":"run",
                            "arguments":"{\"input\":\"text(42)\"}"
                        },
                        {
                            "type":"function_call",
                            "name":"tool_search",
                            "call_id":"lookup",
                            "arguments":"{}"
                        }
                    ]
                }))
            })
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(vec![full.into_bytes()]),
            Protocol::Responses,
            routes(),
            request,
            callback,
            Arc::new(|| {}),
        ))
        .await;
        let events = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        let done = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"].clone())
            .collect::<Vec<_>>();
        let terminal = events.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(
            done,
            terminal["response"]["output"].as_array().unwrap().clone()
        );
        assert_eq!(done[0]["type"], "custom_tool_call");
        assert_eq!(done[0]["namespace"], "functions");
        assert_eq!(done[0]["input"], "text(42)");
        assert_eq!(done[0]["call_id"], "run");
        assert_eq!(done[1]["type"], "tool_search_call");
    }

    #[tokio::test]
    async fn responses_wrapper_restores_codex_registry_events_without_owned_calls() {
        let exec_added = json!({
            "type":"response.output_item.added",
            "sequence_number":0,
            "output_index":0,
            "item":{
                "type":"function_call",
                "id":"fc_run",
                "call_id":"run",
                "name":"exec",
                "arguments":"",
                "status":"in_progress"
            }
        });
        let exec_done = json!({
            "type":"response.output_item.done",
            "sequence_number":1,
            "output_index":0,
            "item":{
                "type":"function_call",
                "id":"fc_run",
                "call_id":"run",
                "name":"exec",
                "arguments":"{\"input\":\"text(42)\"}",
                "status":"completed"
            }
        });
        let search_added = json!({
            "type":"response.output_item.added",
            "sequence_number":2,
            "output_index":1,
            "item":{
                "type":"function_call",
                "id":"search_1",
                "call_id":"search_1",
                "name":"tool_search",
                "arguments":"{}",
                "status":"in_progress"
            }
        });
        let search_done = json!({
            "type":"response.output_item.done",
            "sequence_number":3,
            "output_index":1,
            "item":{
                "type":"function_call",
                "id":"search_1",
                "call_id":"search_1",
                "name":"tool_search",
                "arguments":"{\"query\":\"tools\"}",
                "status":"completed"
            }
        });
        let completed = json!({
            "type":"response.completed",
            "sequence_number":4,
            "response":{
                "id":"resp_registry",
                "status":"completed",
                "output":[
                    exec_done["item"].clone(),
                    search_done["item"].clone()
                ]
            }
        });
        let full = [exec_added, exec_done, search_added, search_done, completed]
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap();
                format!("event: {kind}\ndata: {event}\n\n")
            })
            .collect::<String>();
        let followup_called = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicUsize::new(0));
        let release_counter = released.clone();
        let request = json!({
            "model":"chat",
            "input":[
                {
                    "type":"additional_tools",
                    "tools":[
                        {
                            "type":"namespace",
                            "name":"functions",
                            "tools":[{"type":"custom","name":"exec"}]
                        },
                        {"type":"tool_search","execution":"client"}
                    ]
                },
                {"role":"user","content":"run a tool"}
            ]
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(vec![full.into_bytes()]),
            Protocol::Responses,
            routes(),
            request,
            unused_followup(followup_called.clone()),
            Arc::new(move || {
                release_counter.fetch_add(1, Ordering::SeqCst);
            }),
        ))
        .await;

        assert_eq!(followup_called.load(Ordering::SeqCst), 0);
        assert_eq!(released.load(Ordering::SeqCst), 0);
        assert!(!output.contains("\"type\":\"function_call\""));

        let events = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 5);
        assert_eq!(
            events
                .iter()
                .map(|event| event["sequence_number"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(events[0]["item"]["type"], "custom_tool_call");
        assert_eq!(events[0]["item"]["id"], "ctc_run");
        assert_eq!(events[0]["item"]["namespace"], "functions");
        assert_eq!(events[2]["item"]["type"], "tool_search_call");
        assert_eq!(events[2]["item"]["arguments"], json!({}));

        let done = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"].clone())
            .collect::<Vec<_>>();
        let terminal = events.last().unwrap();
        assert_eq!(
            done,
            terminal["response"]["output"].as_array().unwrap().clone()
        );
        assert_eq!(done[0]["type"], "custom_tool_call");
        assert_eq!(done[0]["input"], "text(42)");
        assert_eq!(done[0]["namespace"], "functions");
        assert_eq!(done[1]["type"], "tool_search_call");
        assert_eq!(done[1]["arguments"], json!({"query":"tools"}));
    }

    #[tokio::test]
    async fn responses_wrapper_converts_custom_input_deltas_and_drops_empty_chunks() {
        let arguments = r#"{"input":"line\nnext"}"#;
        let events_in = [
            json!({
                "type":"response.output_item.added",
                "sequence_number":0,
                "output_index":0,
                "item":{
                    "type":"function_call",
                    "id":"fc_exec",
                    "call_id":"call_exec",
                    "name":"exec",
                    "arguments":"",
                    "status":"in_progress"
                }
            }),
            json!({
                "type":"response.function_call_arguments.delta",
                "sequence_number":1,
                "output_index":0,
                "item_id":"fc_exec",
                "delta":r#"{"input":"line\"#
            }),
            json!({
                "type":"response.function_call_arguments.delta",
                "sequence_number":2,
                "output_index":0,
                "item_id":"fc_exec",
                "delta":r#"nnext""#
            }),
            json!({
                "type":"response.function_call_arguments.delta",
                "sequence_number":3,
                "output_index":0,
                "item_id":"fc_exec",
                "delta":"}"
            }),
            json!({
                "type":"response.function_call_arguments.done",
                "sequence_number":4,
                "output_index":0,
                "item_id":"fc_exec",
                "arguments":arguments
            }),
            json!({
                "type":"response.output_text.delta",
                "sequence_number":5,
                "output_index":1,
                "delta":"ok"
            }),
        ];
        let full = events_in
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap();
                format!("event: {kind}\ndata: {event}\n\n")
            })
            .collect::<String>();
        let followup_called = Arc::new(AtomicUsize::new(0));
        let request = json!({
            "model":"chat",
            "input":[
                {
                    "type":"additional_tools",
                    "tools":[{
                        "type":"namespace",
                        "name":"functions",
                        "tools":[{"type":"custom","name":"exec"}]
                    }]
                },
                {"role":"user","content":"run exec"}
            ]
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(vec![full.into_bytes()]),
            Protocol::Responses,
            routes(),
            request,
            unused_followup(followup_called.clone()),
            Arc::new(|| {}),
        ))
        .await;

        assert_eq!(followup_called.load(Ordering::SeqCst), 0);
        assert!(!output.contains("response.function_call_arguments."));

        let events = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 5);
        assert_eq!(
            events
                .iter()
                .map(|event| event["sequence_number"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 4, 5]
        );
        assert_eq!(events[0]["item"]["type"], "custom_tool_call");
        assert_eq!(events[0]["item"]["id"], "ctc_exec");
        assert_eq!(events[0]["item"]["namespace"], "functions");
        assert_eq!(events[1]["type"], "response.custom_tool_call_input.delta");
        assert_eq!(events[1]["item_id"], "ctc_exec");
        assert_eq!(events[1]["delta"], "line");
        assert_eq!(events[2]["type"], "response.custom_tool_call_input.delta");
        assert_eq!(events[2]["item_id"], "ctc_exec");
        assert_eq!(events[2]["delta"], "\nnext");
        assert_eq!(events[3]["type"], "response.custom_tool_call_input.done");
        assert_eq!(events[3]["item_id"], "ctc_exec");
        assert_eq!(events[3]["input"], "line\nnext");
        assert!(events[3].get("arguments").is_none());
        assert_eq!(events[4]["type"], "response.output_text.delta");
        assert_eq!(events[4]["delta"], "ok");
        assert_eq!(
            format!(
                "{}{}",
                events[1]["delta"].as_str().unwrap(),
                events[2]["delta"].as_str().unwrap()
            ),
            events[3]["input"].as_str().unwrap()
        );
    }

    #[tokio::test]
    async fn followup_failure_emits_protocol_terminal() {
        let finish = json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}});
        let start = json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"image_generation","input":{}}});
        let stop = json!({"type":"content_block_stop","index":0});
        let full = [start, stop, finish]
            .into_iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let request = json!({
            "model":"chat",
            "messages":[{"role":"user","content":"draw"}],
            "max_tokens":64,
            "tools":[
                {"type":"function","name":"image_generation"},
                {"type":"function","name":"read_docs"}
            ],
        });
        let callback: FollowupDispatch = Arc::new(|_| {
            Box::pin(async { Err(FollowupFailure::message(StatusCode::BAD_GATEWAY, "boom")) })
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(vec![full.into_bytes()]),
            Protocol::Messages,
            routes(),
            request,
            callback,
            Arc::new(|| {}),
        ))
        .await;
        assert!(output.contains("event: error"));
        assert!(output.contains("boom"));
    }

    #[tokio::test]
    async fn gemini_stream_replaces_owned_call_at_stop() {
        let call = json!({
            "candidates":[{
                "content":{"parts":[{"functionCall":{"name":"audio_generation","args":{}}}]}
            }]
        });
        let finish = json!({"candidates":[{"finishReason":"STOP"}]});
        let full = format!("data: {call}\n\ndata: {finish}\n\n");
        let released = Arc::new(AtomicUsize::new(0));
        let release_counter = released.clone();
        let request = json!({
            "model":"chat",
            "contents":[{"role":"user","parts":[{"text":"make audio"}]}],
            "tools":[{"function_declarations":[{"name":"audio_generation"}]}],
        });
        let output = collected(wrap_stream_body(
            body_from_chunks(vec![full.into_bytes()]),
            Protocol::Gemini,
            routes(),
            request,
            unused_followup(Arc::new(AtomicUsize::new(0))),
            Arc::new(move || {
                release_counter.fetch_add(1, Ordering::SeqCst);
            }),
        ))
        .await;
        assert_eq!(released.load(Ordering::SeqCst), 1);
        assert!(!output.contains("audio_generation"));
        assert!(output.contains("Audio model IDs: audio-model"));
    }
}
