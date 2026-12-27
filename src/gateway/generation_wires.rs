//! Protocol adaptation for gateway-owned media-guide tool calls.
//!
//! Upstream Chat Completions, Anthropic Messages and Gemini responses may ask
//! to call an `image_generation`, `video_generation` or `audio_generation`
//! helper that the client never declared.  This module hides those calls,
//! reports the calls to an asynchronous followup layer and merges the followup
//! answer back into the client's wire format.  It performs no I/O; callers own
//! request execution and authentication.

use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fmt;

use super::generation_requests::{GenerationCall, MediaRoutes, Protocol};

/// Wire protocol used to expose and translate a generation helper call.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum WireProtocol {
    Responses,
    Chat,
    Messages,
    Gemini,
}

#[cfg(test)]
impl WireProtocol {
    /// Match the call-type spellings accepted by the Python proxy.
    pub fn parse(raw: &str) -> Option<Self> {
        let lowered = raw.trim().to_ascii_lowercase();
        let wire = lowered.rsplit('.').next().unwrap_or(&lowered);
        match wire {
            "responses" | "aresponses" => Some(Self::Responses),
            "completion" | "acompletion" | "chat_completion" | "achat_completion" => {
                Some(Self::Chat)
            }
            "messages"
            | "amessages"
            | "anthropic"
            | "anthropic_messages"
            | "aanthropic_messages" => Some(Self::Messages),
            "generate_content"
            | "agenerate_content"
            | "generate_content_stream"
            | "agenerate_content_stream"
            | "stream_generate_content"
            | "astream_generate_content" => Some(Self::Gemini),
            _ => None,
        }
    }
}

impl From<Protocol> for WireProtocol {
    fn from(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Responses => Self::Responses,
            Protocol::Chat => Self::Chat,
            Protocol::Messages => Self::Messages,
            Protocol::Gemini => Self::Gemini,
        }
    }
}

impl From<WireProtocol> for Protocol {
    fn from(protocol: WireProtocol) -> Self {
        match protocol {
            WireProtocol::Responses => Self::Responses,
            WireProtocol::Chat => Self::Chat,
            WireProtocol::Messages => Self::Messages,
            WireProtocol::Gemini => Self::Gemini,
        }
    }
}

/// Names of the media helpers injected for this turn.
pub type RouteSet = BTreeSet<String>;

impl From<&MediaRoutes> for RouteSet {
    fn from(routes: &MediaRoutes) -> Self {
        routes.names().map(str::to_owned).collect()
    }
}

#[cfg(test)]
pub fn route_set<I, S>(names: I) -> RouteSet
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    names.into_iter().map(Into::into).collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WireError(String);

impl WireError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for WireError {}

/// The helper call extracted from an upstream response or stream frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WireCall {
    pub id: Option<String>,
    pub call_id: Option<String>,
    pub name: String,
}

impl WireCall {
    fn from_tool_call(part: &Value) -> Option<Self> {
        Self::from_non_tool_use_part(part)
    }

    fn from_tool_use(block: &Value) -> Option<Self> {
        let object = block.as_object()?;
        let name = object.get("name")?.as_str()?.to_owned();
        Some(Self {
            id: truthy_string(object, &["id"]),
            call_id: truthy_string(object, &["call_id"]),
            name,
        })
    }

    fn from_non_tool_use_part(part: &Value) -> Option<Self> {
        let object = part.as_object()?;
        let function = first_truthy_object(object, &["function", "functionCall", "function_call"])?;
        let name = function.get("name")?.as_str()?.to_owned();
        let id = truthy_string(object, &["id"]).or_else(|| truthy_string(function, &["id"]));
        Some(Self {
            id,
            call_id: None,
            name,
        })
    }

    fn from_part(part: &Value) -> Option<Self> {
        if part.get("type").and_then(Value::as_str) == Some("tool_use") {
            Self::from_tool_use(part)
        } else {
            Self::from_non_tool_use_part(part)
        }
    }
}

impl From<GenerationCall> for WireCall {
    fn from(call: GenerationCall) -> Self {
        Self {
            id: call.id,
            call_id: call.call_id,
            name: call.name,
        }
    }
}

impl From<WireCall> for GenerationCall {
    fn from(call: WireCall) -> Self {
        Self {
            call_id: call.call_id,
            id: call.id,
            name: call.name,
        }
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn first_truthy<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find(|value| truthy(value))
}

fn first_truthy_object<'a>(
    object: &'a Map<String, Value>,
    keys: &[&str],
) -> Option<&'a Map<String, Value>> {
    first_truthy(object, keys).and_then(Value::as_object)
}

fn truthy_string(object: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    first_truthy(object, keys)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn call_name(part: &Value) -> Option<String> {
    WireCall::from_part(part).map(|call| call.name)
}

fn string_or_falsey(value: Option<&Value>, what: &str) -> Result<Option<String>, WireError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if !truthy(value) {
        return Ok(None);
    }
    value
        .as_str()
        .map(|text| Some(text.to_owned()))
        .ok_or_else(|| WireError::new(format!("{what} must be a string or null")))
}

fn array_or_empty(value: Option<&Value>, what: &str) -> Result<Vec<Value>, WireError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if let Some(items) = value.as_array() {
        return Ok(items.clone());
    }
    if !truthy(value) {
        return Ok(Vec::new());
    }
    Err(WireError::new(format!("{what} must be a list")))
}

/// What the gateway should do before returning a non-streaming response.
#[derive(Debug)]
pub enum CompleteStep {
    Unchanged,
    Followup {
        calls: Vec<WireCall>,
        pending: PendingCompletion,
    },
}

#[derive(Debug)]
pub struct PendingCompletion {
    payload: Value,
    protocol: WireProtocol,
    routes: RouteSet,
}

impl PendingCompletion {
    /// Merge the result of the internal followup request into the payload.
    pub fn finish(self, answer: FollowupAnswer) -> Result<Value, WireError> {
        complete_with_answer(self.payload, self.protocol, &self.routes, answer)
    }
}

#[derive(Clone, Debug)]
pub enum FollowupAnswer {
    /// The followup returned the manual directly instead of another API reply.
    Text(String),
    /// A Chat, Messages or Gemini response payload.
    Payload(Value),
}

/// Return either the untouched response or the owned calls that need a followup.
pub fn prepare_complete(payload: Value, protocol: WireProtocol, routes: &RouteSet) -> CompleteStep {
    if protocol == WireProtocol::Responses
        || payload.get("error").is_some_and(truthy)
        || routes.is_empty()
    {
        return CompleteStep::Unchanged;
    }
    let Some(calls) = owned_complete_calls(&payload, protocol, routes) else {
        return CompleteStep::Unchanged;
    };
    CompleteStep::Followup {
        calls,
        pending: PendingCompletion {
            payload,
            protocol,
            routes: routes.clone(),
        },
    }
}

fn owned_complete_calls(
    payload: &Value,
    protocol: WireProtocol,
    routes: &RouteSet,
) -> Option<Vec<WireCall>> {
    match protocol {
        WireProtocol::Chat => {
            let choices = payload.get("choices")?.as_array()?;
            let choice = choices.first()?.as_object()?;
            let message = choice.get("message")?.as_object()?;
            let calls = message.get("tool_calls");
            let calls = match calls {
                None | Some(Value::Null) => return None,
                Some(Value::Array(calls)) => calls,
                Some(_) => return None,
            };
            let owned = calls
                .iter()
                .filter_map(|call| WireCall::from_tool_call(call))
                .filter(|call| routes.contains(&call.name))
                .collect::<Vec<_>>();
            if owned.is_empty()
                || choice.get("finish_reason").and_then(Value::as_str) != Some("tool_calls")
            {
                None
            } else {
                Some(owned)
            }
        }
        WireProtocol::Messages => {
            let content = payload.get("content")?.as_array()?;
            let owned = content
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                .filter_map(WireCall::from_tool_use)
                .filter(|call| routes.contains(&call.name))
                .collect::<Vec<_>>();
            if owned.is_empty()
                || payload.get("stop_reason").and_then(Value::as_str) != Some("tool_use")
            {
                None
            } else {
                Some(owned)
            }
        }
        WireProtocol::Gemini => {
            let candidates = payload.get("candidates")?.as_array()?;
            let candidate = candidates.first()?.as_object()?;
            let content = candidate.get("content").and_then(Value::as_object);
            let parts = content
                .and_then(|content| content.get("parts"))
                .and_then(Value::as_array);
            let owned = parts
                .into_iter()
                .flatten()
                .filter(|part| {
                    part.as_object().is_some_and(|object| {
                        first_truthy(object, &["functionCall", "function_call"]).is_some()
                    })
                })
                .filter_map(WireCall::from_non_tool_use_part)
                .filter(|call| routes.contains(&call.name))
                .collect::<Vec<_>>();
            let finish = candidate
                .get("finishReason")
                .filter(|value| truthy(value))
                .or_else(|| candidate.get("finish_reason").filter(|value| truthy(value)));
            if owned.is_empty() || finish.and_then(Value::as_str) != Some("STOP") {
                None
            } else {
                Some(owned)
            }
        }
        WireProtocol::Responses => None,
    }
}

enum ReadValue {
    ChatMessage(Map<String, Value>),
    MessagesBlocks(Vec<Value>),
    GeminiParts(Vec<Value>),
}

fn normalize_answer(
    answer: FollowupAnswer,
    protocol: WireProtocol,
) -> Result<ReadValue, WireError> {
    match answer {
        FollowupAnswer::Text(text) => match protocol {
            WireProtocol::Chat => Ok(ReadValue::ChatMessage(Map::from_iter([(
                "content".into(),
                Value::String(text),
            )]))),
            WireProtocol::Messages => Ok(ReadValue::MessagesBlocks(vec![json!({
                "type": "text",
                "text": text,
            })])),
            WireProtocol::Gemini => Ok(ReadValue::GeminiParts(vec![json!({"text": text})])),
            WireProtocol::Responses => Err(WireError::new("responses has no wire adapter")),
        },
        FollowupAnswer::Payload(payload) => match protocol {
            WireProtocol::Chat => payload
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first())
                .and_then(|choice| choice.get("message"))
                .and_then(Value::as_object)
                .cloned()
                .map(ReadValue::ChatMessage)
                .ok_or_else(|| WireError::new("chat followup is missing choices[0].message")),
            WireProtocol::Messages => payload
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .map(ReadValue::MessagesBlocks)
                .ok_or_else(|| WireError::new("messages followup is missing content")),
            WireProtocol::Gemini => payload
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|candidates| candidates.first())
                .and_then(|candidate| candidate.get("content"))
                .and_then(|content| content.get("parts"))
                .and_then(Value::as_array)
                .cloned()
                .map(ReadValue::GeminiParts)
                .ok_or_else(|| {
                    WireError::new("gemini followup is missing candidates[0].content.parts")
                }),
            WireProtocol::Responses => Err(WireError::new("responses has no wire adapter")),
        },
    }
}

fn complete_with_answer(
    payload: Value,
    protocol: WireProtocol,
    routes: &RouteSet,
    answer: FollowupAnswer,
) -> Result<Value, WireError> {
    let read = normalize_answer(answer, protocol)?;
    match (protocol, read) {
        (WireProtocol::Chat, ReadValue::ChatMessage(result_message)) => {
            let mut updated = payload.clone();
            let choices = payload
                .get("choices")
                .and_then(Value::as_array)
                .ok_or_else(|| WireError::new("chat payload is missing choices"))?;
            let mut choice = choices
                .first()
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| WireError::new("chat payload is missing choices[0]"))?;
            let original_message = choice
                .get("message")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| WireError::new("chat payload is missing choices[0].message"))?;

            let mut calls = Vec::new();
            for call in array_or_empty(original_message.get("tool_calls"), "tool_calls")? {
                if !call.is_object() {
                    return Err(WireError::new("chat tool_calls entries must be objects"));
                }
                let owned = call_name(&call).is_some_and(|name| routes.contains(&name));
                if !owned {
                    calls.push(call);
                }
            }
            calls.extend(array_or_empty(
                result_message.get("tool_calls"),
                "followup tool_calls",
            )?);

            let mut texts = Vec::new();
            if let Some(text) =
                string_or_falsey(original_message.get("content"), "message.content")?
            {
                texts.push(text);
            }
            if let Some(text) = string_or_falsey(result_message.get("content"), "followup content")?
            {
                texts.push(text);
            }
            let text = texts.join("\n");

            let mut message = original_message;
            message.insert(
                "content".into(),
                if text.is_empty() {
                    Value::Null
                } else {
                    Value::String(text)
                },
            );
            message.insert(
                "tool_calls".into(),
                if calls.is_empty() {
                    Value::Null
                } else {
                    Value::Array(calls.clone())
                },
            );
            choice.insert("message".into(), Value::Object(message));
            choice.insert(
                "finish_reason".into(),
                Value::String(
                    if calls.is_empty() {
                        "stop"
                    } else {
                        "tool_calls"
                    }
                    .into(),
                ),
            );
            let mut next_choices = vec![Value::Object(choice)];
            next_choices.extend(choices.iter().skip(1).cloned());
            updated["choices"] = Value::Array(next_choices);
            Ok(updated)
        }
        (WireProtocol::Messages, ReadValue::MessagesBlocks(result_blocks)) => {
            let mut updated = payload.clone();
            let original = payload
                .get("content")
                .and_then(Value::as_array)
                .ok_or_else(|| WireError::new("messages payload is missing content"))?;
            let mut blocks = Vec::new();
            for block in original {
                if !block.is_object() {
                    return Err(WireError::new("messages content entries must be objects"));
                }
                let owned = block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| routes.contains(name));
                if !owned {
                    blocks.push(block.clone());
                }
            }
            blocks.extend(result_blocks);
            let has_tool_use = blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"));
            updated["content"] = Value::Array(blocks);
            updated["stop_reason"] =
                Value::String(if has_tool_use { "tool_use" } else { "end_turn" }.into());
            Ok(updated)
        }
        (WireProtocol::Gemini, ReadValue::GeminiParts(result_parts)) => {
            let mut updated = payload.clone();
            let candidates = payload
                .get("candidates")
                .and_then(Value::as_array)
                .ok_or_else(|| WireError::new("gemini payload is missing candidates"))?;
            let mut candidate = candidates
                .first()
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| WireError::new("gemini payload is missing candidates[0]"))?;
            let mut content = candidate
                .get("content")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let original_parts = content.get("parts");
            let original_parts = match original_parts {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(parts)) => parts.clone(),
                Some(_) => return Err(WireError::new("gemini content.parts must be a list")),
            };
            let mut parts = Vec::new();
            for part in original_parts {
                if !part.is_object() {
                    return Err(WireError::new("gemini parts entries must be objects"));
                }
                let owned = call_name(&part).is_some_and(|name| routes.contains(&name));
                if !owned {
                    parts.push(part);
                }
            }
            parts.extend(result_parts);
            content.insert("parts".into(), Value::Array(parts));
            candidate.insert("content".into(), Value::Object(content));
            let mut next_candidates = vec![Value::Object(candidate)];
            next_candidates.extend(candidates.iter().skip(1).cloned());
            updated["candidates"] = Value::Array(next_candidates);
            Ok(updated)
        }
        _ => Err(WireError::new("protocol and followup answer do not match")),
    }
}

/// Result of feeding one upstream stream frame into [`WireStream`].
#[derive(Debug, PartialEq)]
pub enum StreamFeed {
    /// Forward these adapted frames.  An empty vector intentionally hides the
    /// upstream frame.
    Events(Vec<Value>),
    /// Await the followup request, then call `pending.finish(answer)`.
    Followup {
        calls: Vec<WireCall>,
        pending: PendingStream,
    },
}

#[derive(Debug, PartialEq)]
pub struct PendingStream {
    inner: PendingStreamKind,
}

#[derive(Debug, PartialEq)]
enum PendingStreamKind {
    Chat {
        event: Value,
        choice: Map<String, Value>,
        delta: Map<String, Value>,
        exposed: Vec<Value>,
        client_tools: usize,
    },
    Messages {
        event: Value,
        block_index: i64,
        client_tools: usize,
    },
    Gemini {
        event: Value,
        kept: Vec<Value>,
    },
}

impl PendingStream {
    /// Emit the final adapted frame(s) after the followup request completes.
    pub fn finish(self, answer: FollowupAnswer) -> Result<Vec<Value>, WireError> {
        match self.inner {
            PendingStreamKind::Chat {
                event,
                choice,
                mut delta,
                exposed,
                mut client_tools,
            } => {
                let ReadValue::ChatMessage(result) = normalize_answer(answer, WireProtocol::Chat)?
                else {
                    return Err(WireError::new("chat followup answer has the wrong shape"));
                };
                let result_calls = array_or_empty(result.get("tool_calls"), "followup tool_calls")?;
                let start = client_tools;
                let mut calls = Vec::with_capacity(result_calls.len());
                for (offset, call) in result_calls.into_iter().enumerate() {
                    if !call.is_object() {
                        return Err(WireError::new(
                            "chat followup tool_calls entries must be objects",
                        ));
                    }
                    let mut call = call;
                    call["index"] = json!(start + offset);
                    calls.push(call);
                }
                client_tools += calls.len();

                let mut content =
                    string_or_falsey(delta.get("content"), "delta.content")?.unwrap_or_default();
                content.push_str(
                    &string_or_falsey(result.get("content"), "followup content")?
                        .unwrap_or_default(),
                );
                delta.insert("content".into(), Value::String(content));
                let mut all_calls = exposed;
                all_calls.extend(calls);
                delta.insert(
                    "tool_calls".into(),
                    if all_calls.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(all_calls)
                    },
                );

                let mut first = event.clone();
                first["usage"] = Value::Null;
                let mut first_choice = choice.clone();
                first_choice.insert("delta".into(), Value::Object(delta));
                first_choice.insert("finish_reason".into(), Value::Null);
                first["choices"] = Value::Array(vec![Value::Object(first_choice)]);

                let mut second = event;
                let mut second_choice = choice;
                second_choice.insert("delta".into(), Value::Object(Map::new()));
                second_choice.insert(
                    "finish_reason".into(),
                    Value::String(
                        if client_tools > 0 {
                            "tool_calls"
                        } else {
                            "stop"
                        }
                        .into(),
                    ),
                );
                second["choices"] = Value::Array(vec![Value::Object(second_choice)]);
                Ok(vec![first, second])
            }
            PendingStreamKind::Messages {
                event,
                block_index,
                mut client_tools,
            } => {
                let ReadValue::MessagesBlocks(result) =
                    normalize_answer(answer, WireProtocol::Messages)?
                else {
                    return Err(WireError::new(
                        "messages followup answer has the wrong shape",
                    ));
                };
                let mut emitted = Vec::new();
                for (offset, block) in result.into_iter().enumerate() {
                    let index = block_index + offset as i64;
                    let object = block.as_object().ok_or_else(|| {
                        WireError::new("messages followup blocks must be objects")
                    })?;
                    let mut start = block.clone();
                    let delta = match object.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            client_tools += 1;
                            start["input"] = Map::new().into();
                            let input = object.get("input").ok_or_else(|| {
                                WireError::new("messages tool_use block is missing input")
                            })?;
                            Some(json!({
                                "type": "input_json_delta",
                                "partial_json": python_json_dumps(input),
                            }))
                        }
                        Some("text") => {
                            let text = object.get("text").ok_or_else(|| {
                                WireError::new("messages text block is missing text")
                            })?;
                            start["text"] = Value::String(String::new());
                            Some(json!({
                                "type": "text_delta",
                                "text": text,
                            }))
                        }
                        _ => None,
                    };
                    emitted.push(json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": start,
                    }));
                    if let Some(delta) = delta {
                        emitted.push(json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": delta,
                        }));
                    }
                    emitted.push(json!({
                        "type": "content_block_stop",
                        "index": index,
                    }));
                }

                let mut final_event = event;
                let original_delta = final_event
                    .get("delta")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut final_delta = original_delta;
                final_delta.insert(
                    "stop_reason".into(),
                    Value::String(
                        if client_tools > 0 {
                            "tool_use"
                        } else {
                            "end_turn"
                        }
                        .into(),
                    ),
                );
                final_event["delta"] = Value::Object(final_delta);
                emitted.push(final_event);
                Ok(emitted)
            }
            PendingStreamKind::Gemini { event, mut kept } => {
                let ReadValue::GeminiParts(result) =
                    normalize_answer(answer, WireProtocol::Gemini)?
                else {
                    return Err(WireError::new("gemini followup answer has the wrong shape"));
                };
                let mut event = event;
                let candidates = event
                    .get("candidates")
                    .and_then(Value::as_array)
                    .cloned()
                    .ok_or_else(|| WireError::new("gemini event is missing candidates"))?;
                let candidate = candidates
                    .first()
                    .and_then(Value::as_object)
                    .cloned()
                    .ok_or_else(|| WireError::new("gemini event is missing candidates[0]"))?;
                kept.extend(result);
                let mut content = candidate
                    .get("content")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                content.insert("parts".into(), Value::Array(kept));
                let mut candidate = candidate;
                candidate.insert("content".into(), Value::Object(content));
                let mut next_candidates = vec![Value::Object(candidate)];
                next_candidates.extend(candidates.iter().skip(1).cloned());
                event["candidates"] = Value::Array(next_candidates);
                Ok(vec![event])
            }
        }
    }
}

/// Stateful protocol adapter for one upstream stream.
#[derive(Debug)]
pub struct WireStream {
    protocol: WireProtocol,
    routes: RouteSet,
    calls: Vec<(i64, WireCall)>,
    hidden: BTreeSet<i64>,
    block_index: i64,
    closed: BTreeSet<i64>,
    finished: bool,
    client_tools: usize,
}

impl WireStream {
    pub fn new(protocol: WireProtocol, routes: &RouteSet) -> Self {
        Self {
            protocol,
            routes: routes.clone(),
            calls: Vec::new(),
            hidden: BTreeSet::new(),
            block_index: 0,
            closed: BTreeSet::new(),
            finished: false,
            client_tools: 0,
        }
    }

    /// Whether this protocol should hand the parsed event to [`feed`](Self::feed).
    pub fn matches(&self, event: &Value) -> bool {
        match self.protocol {
            WireProtocol::Chat => event.get("choices").is_some(),
            WireProtocol::Gemini => event.get("candidates").is_some(),
            WireProtocol::Messages => {
                event
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        kind.starts_with("content_block_") || kind.starts_with("message_")
                    })
            }
            WireProtocol::Responses => false,
        }
    }

    /// Feed one already-parsed upstream event.
    pub fn feed(&mut self, event: Value) -> StreamFeed {
        if self.finished || event.get("error").is_some_and(truthy) {
            self.finished = true;
            return StreamFeed::Events(vec![event]);
        }
        match self.protocol {
            WireProtocol::Chat => self.feed_chat(event),
            WireProtocol::Messages => self.feed_messages(event),
            WireProtocol::Gemini => self.feed_gemini(event),
            WireProtocol::Responses => StreamFeed::Events(vec![event]),
        }
    }

    fn all_calls(&self) -> Vec<WireCall> {
        self.calls.iter().map(|(_, call)| call.clone()).collect()
    }

    fn remember_call(&mut self, index: i64, call: WireCall) {
        if let Some((_, existing)) = self.calls.iter_mut().find(|(key, _)| *key == index) {
            *existing = call;
        } else {
            self.calls.push((index, call));
        }
    }

    fn feed_chat(&mut self, event: Value) -> StreamFeed {
        let Some(choices) = event.get("choices").and_then(Value::as_array) else {
            return StreamFeed::Events(vec![event]);
        };
        let Some(first_choice) = choices.first().and_then(Value::as_object) else {
            return StreamFeed::Events(vec![event]);
        };
        let mut choice = first_choice.clone();
        let mut delta = choice
            .get("delta")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut exposed = Vec::new();

        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for tool_call in tool_calls {
                let Some(object) = tool_call.as_object() else {
                    continue;
                };
                let index = object.get("index").and_then(Value::as_i64).unwrap_or(0);
                let function = object.get("function").and_then(Value::as_object);
                let name = function
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str);
                if name.is_some_and(|name| self.routes.contains(name)) {
                    self.hidden.insert(index);
                    if let Some(call) = WireCall::from_tool_call(tool_call) {
                        self.remember_call(index, call);
                    }
                }
                if !self.hidden.contains(&index) {
                    let visible = (index + 1 - self.hidden.len() as i64).max(0) as usize;
                    self.client_tools = self.client_tools.max(visible);
                    let hidden_before = self.hidden.range(..index).count() as i64;
                    let mut exposed_call = tool_call.clone();
                    exposed_call["index"] = json!(index - hidden_before);
                    exposed.push(exposed_call);
                }
            }
        }

        if self.hidden.is_empty() {
            return StreamFeed::Events(vec![event]);
        }
        delta.insert(
            "tool_calls".into(),
            if exposed.is_empty() {
                Value::Null
            } else {
                Value::Array(exposed.clone())
            },
        );

        let finish_value = choice.get("finish_reason").cloned().unwrap_or(Value::Null);
        if finish_value.as_str() == Some("tool_calls") {
            self.finished = true;
            return StreamFeed::Followup {
                calls: self.all_calls(),
                pending: PendingStream {
                    inner: PendingStreamKind::Chat {
                        event,
                        choice,
                        delta,
                        exposed,
                        client_tools: self.client_tools,
                    },
                },
            };
        }
        if !truthy(&finish_value) && !delta.values().any(truthy) {
            return StreamFeed::Events(Vec::new());
        }
        choice.insert("delta".into(), Value::Object(delta));
        let mut adapted = event;
        adapted["choices"] = Value::Array(vec![Value::Object(choice)]);
        StreamFeed::Events(vec![adapted])
    }

    fn feed_messages(&mut self, event: Value) -> StreamFeed {
        let kind = event.get("type").and_then(Value::as_str).map(str::to_owned);
        if kind.as_deref() == Some("content_block_start") {
            if let Some(block) = event.get("content_block").and_then(Value::as_object)
                && block.get("type").and_then(Value::as_str) == Some("tool_use")
                && let Some(index) = event.get("index").and_then(Value::as_i64)
            {
                if block
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| self.routes.contains(name))
                {
                    self.hidden.insert(index);
                    if let Some(call) = WireCall::from_tool_use(event.get("content_block").unwrap())
                    {
                        self.remember_call(index, call);
                    }
                } else {
                    self.client_tools += 1;
                }
            }
        }

        if let Some(index) = event.get("index").and_then(Value::as_i64) {
            if self.hidden.contains(&index) {
                if kind.as_deref() == Some("content_block_stop") {
                    self.closed.insert(index);
                }
                return StreamFeed::Events(Vec::new());
            }
            let hidden_before = self.hidden.range(..index).count() as i64;
            let visible = index - hidden_before;
            self.block_index = self.block_index.max(visible + 1);
            if visible == index {
                return StreamFeed::Events(vec![event]);
            }
            let mut adapted = event;
            adapted["index"] = json!(visible);
            return StreamFeed::Events(vec![adapted]);
        }

        let stop_reason = event
            .get("delta")
            .and_then(|delta| delta.get("stop_reason"))
            .and_then(Value::as_str);
        if kind.as_deref() == Some("message_delta")
            && !self.hidden.is_empty()
            && self.closed == self.hidden
            && stop_reason == Some("tool_use")
        {
            self.finished = true;
            return StreamFeed::Followup {
                calls: self.all_calls(),
                pending: PendingStream {
                    inner: PendingStreamKind::Messages {
                        event,
                        block_index: self.block_index,
                        client_tools: self.client_tools,
                    },
                },
            };
        }
        StreamFeed::Events(vec![event])
    }

    fn feed_gemini(&mut self, event: Value) -> StreamFeed {
        let Some(candidates) = event.get("candidates").and_then(Value::as_array) else {
            return StreamFeed::Events(vec![event]);
        };
        let Some(first_candidate) = candidates.first().and_then(Value::as_object) else {
            return StreamFeed::Events(vec![event]);
        };
        let mut candidate = first_candidate.clone();
        let mut content = candidate
            .get("content")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let parts = content
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut kept = Vec::new();
        for part in parts {
            let name = call_name(&part);
            if name.as_ref().is_some_and(|name| self.routes.contains(name)) {
                if let Some(call) = WireCall::from_part(&part) {
                    self.calls.push((self.calls.len() as i64, call));
                }
            } else {
                kept.push(part);
            }
        }
        if self.calls.is_empty() {
            return StreamFeed::Events(vec![event]);
        }

        let finish = candidate
            .get("finishReason")
            .filter(|value| truthy(value))
            .or_else(|| candidate.get("finish_reason").filter(|value| truthy(value)));
        if finish.and_then(Value::as_str) == Some("STOP") {
            self.finished = true;
            return StreamFeed::Followup {
                calls: self.all_calls(),
                pending: PendingStream {
                    inner: PendingStreamKind::Gemini { event, kept },
                },
            };
        }

        content.insert("parts".into(), Value::Array(kept));
        candidate.insert("content".into(), Value::Object(content));
        let mut next_candidates = vec![Value::Object(candidate)];
        next_candidates.extend(candidates.iter().skip(1).cloned());
        let mut adapted = event;
        adapted["candidates"] = Value::Array(next_candidates);
        StreamFeed::Events(vec![adapted])
    }
}

/// Serialize like Python's default `json.dumps` for the JSON values found in
/// tool arguments.  In particular, Messages emits spaces after separators and
/// escapes non-ASCII text.
fn python_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_json_string(text),
        Value::Array(items) => {
            let values = items.iter().map(python_json_dumps).collect::<Vec<_>>();
            format!("[{}]", values.join(", "))
        }
        Value::Object(object) => {
            let values = object
                .iter()
                .map(|(key, value)| {
                    format!("{}: {}", python_json_string(key), python_json_dumps(value))
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", values.join(", "))
        }
    }
}

fn python_json_string(text: &str) -> String {
    let encoded = serde_json::to_string(text).expect("serializing a string cannot fail");
    let mut output = String::with_capacity(encoded.len());
    for character in encoded.chars() {
        if character.is_ascii() {
            output.push(character);
        } else {
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                output.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes() -> RouteSet {
        route_set(["image_generation", "video_generation", "audio_generation"])
    }

    fn followup_events(step: StreamFeed) -> (Vec<WireCall>, PendingStream) {
        match step {
            StreamFeed::Followup { calls, pending } => (calls, pending),
            StreamFeed::Events(events) => panic!("expected followup, got {events:?}"),
        }
    }

    #[test]
    fn parses_all_upstream_protocol_spellings() {
        assert_eq!(
            WireProtocol::parse("litellm.acompletion"),
            Some(WireProtocol::Chat)
        );
        assert_eq!(WireProtocol::parse("unknown"), None);
        assert_eq!(
            WireProtocol::parse("aanthropic_messages"),
            Some(WireProtocol::Messages)
        );
        assert_eq!(
            WireProtocol::parse("agenerate_content_stream"),
            Some(WireProtocol::Gemini)
        );
        assert_eq!(
            WireProtocol::parse("aresponses"),
            Some(WireProtocol::Responses)
        );
    }

    #[test]
    fn converts_shared_generation_types_without_losing_identity() {
        let mut media = MediaRoutes::default();
        media.set("video_generation", vec!["video-model".into()]);
        let converted: RouteSet = (&media).into();
        assert!(converted.contains("video_generation"));
        let call: GenerationCall = WireCall {
            id: Some("id-1".into()),
            call_id: Some("call-1".into()),
            name: "video_generation".into(),
        }
        .into();
        assert_eq!(call.call_id.as_deref(), Some("call-1"));
        assert_eq!(call.id.as_deref(), Some("id-1"));
        assert_eq!(Protocol::from(WireProtocol::Gemini), Protocol::Gemini);
    }

    #[test]
    fn chat_complete_hides_owned_call_and_merges_client_call() {
        let payload = json!({
            "id": "chat-1",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "make both",
                    "tool_calls": [
                        {"id":"hidden","type":"function","function":{"name":"video_generation","arguments":"{}"}},
                        {"id":"client","type":"function","function":{"name":"read_docs","arguments":"{}"}}
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let CompleteStep::Followup { calls, pending } =
            prepare_complete(payload, WireProtocol::Chat, &routes())
        else {
            panic!("expected owned call");
        };
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id.as_deref(), Some("hidden"));
        let updated = pending
            .finish(FollowupAnswer::Payload(json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "guide",
                        "tool_calls": [{"id":"next","type":"function","function":{"name":"read_docs","arguments":"{\"x\":1}"}}]
                    }
                }]
            })))
            .unwrap();
        assert_eq!(updated["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            updated["choices"][0]["message"]["content"],
            "make both\nguide"
        );
        assert_eq!(
            updated["choices"][0]["message"]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            updated["choices"][0]["message"]["tool_calls"][0]["id"],
            "client"
        );
        assert_eq!(
            updated["choices"][0]["message"]["tool_calls"][1]["id"],
            "next"
        );
        assert!(!updated.to_string().contains("video_generation"));
    }

    #[test]
    fn chat_text_followup_clears_calls_and_finishes_as_stop() {
        let payload = json!({
            "choices": [{
                "message": {"content": null, "tool_calls": [{"id":"h","type":"function","function":{"name":"image_generation","arguments":"{}"}}]},
                "finish_reason": "tool_calls"
            }]
        });
        let CompleteStep::Followup { pending, .. } =
            prepare_complete(payload, WireProtocol::Chat, &routes())
        else {
            panic!("expected owned call");
        };
        let updated = pending
            .finish(FollowupAnswer::Text("manual".into()))
            .unwrap();
        assert_eq!(updated["choices"][0]["message"]["content"], "manual");
        assert!(updated["choices"][0]["message"]["tool_calls"].is_null());
        assert_eq!(updated["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn complete_leaves_errors_other_tools_and_wrong_finish_untouched() {
        let error = json!({"error":{"message":"bad"},"choices":[{"message":{"tool_calls":[{"function":{"name":"image_generation"}}]},"finish_reason":"tool_calls"}]});
        assert!(matches!(
            prepare_complete(error, WireProtocol::Chat, &routes()),
            CompleteStep::Unchanged
        ));

        let client = json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"lookup"}}]},"finish_reason":"tool_calls"}]});
        assert!(matches!(
            prepare_complete(client, WireProtocol::Chat, &routes()),
            CompleteStep::Unchanged
        ));

        let wrong_finish = json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"image_generation"}}]},"finish_reason":"stop"}]});
        assert!(matches!(
            prepare_complete(wrong_finish, WireProtocol::Chat, &routes()),
            CompleteStep::Unchanged
        ));
    }

    #[test]
    fn messages_complete_preserves_visible_blocks_and_stop_reason() {
        let payload = json!({
            "type": "message",
            "content": [
                {"type":"text","text":"thinking"},
                {"type":"tool_use","id":"owned","name":"image_generation","input":{}},
                {"type":"tool_use","id":"client","name":"lookup","input":{"q":"x"}}
            ],
            "stop_reason": "tool_use"
        });
        let CompleteStep::Followup { calls, pending } =
            prepare_complete(payload, WireProtocol::Messages, &routes())
        else {
            panic!("expected owned call");
        };
        assert_eq!(calls[0].id.as_deref(), Some("owned"));
        let updated = pending
            .finish(FollowupAnswer::Payload(json!({
                "content": [{"type":"text","text":"manual"}]
            })))
            .unwrap();
        assert_eq!(updated["stop_reason"], "tool_use");
        assert_eq!(updated["content"].as_array().unwrap().len(), 3);
        assert_eq!(updated["content"][1]["id"], "client");
        assert_eq!(updated["content"][2]["text"], "manual");
        assert!(!updated.to_string().contains("image_generation"));
    }

    #[test]
    fn gemini_complete_replaces_owned_function_call_with_followup_parts() {
        let payload = json!({
            "candidates": [{
                "content": {"role":"model","parts":[
                    {"text":"checking"},
                    {"functionCall":{"name":"audio_generation","args":{}}}
                ]},
                "finishReason":"STOP",
                "index":0
            }, {"index":1}]
        });
        let CompleteStep::Followup { calls, pending } =
            prepare_complete(payload, WireProtocol::Gemini, &routes())
        else {
            panic!("expected owned call");
        };
        assert_eq!(calls[0].name, "audio_generation");
        let updated = pending
            .finish(FollowupAnswer::Payload(json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "functionCall": {"name": "lookup", "args": {"x": 1}}
                        }]
                    }
                }]
            })))
            .unwrap();
        assert_eq!(updated["candidates"][0]["content"]["role"], "model");
        assert_eq!(
            updated["candidates"][0]["content"]["parts"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            updated["candidates"][0]["content"]["parts"][0]["text"],
            "checking"
        );
        assert_eq!(updated["candidates"][1]["index"], 1);
        assert!(!updated.to_string().contains("audio_generation"));
    }

    #[test]
    fn streaming_chat_hides_owned_arguments_and_returns_client_call() {
        let mut stream = WireStream::new(WireProtocol::Chat, &routes());
        let first = json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"owned","type":"function","function":{"name":"video_generation","arguments":"{"}}
        ]}}]});
        assert!(matches!(stream.feed(first), StreamFeed::Events(events) if events.is_empty()));
        let finish = json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"}"}},
            {"index":1,"id":"client","type":"function","function":{"name":"lookup","arguments":"{}"}}
        ]},"finish_reason":"tool_calls"}]});
        let (calls, pending) = followup_events(stream.feed(finish));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id.as_deref(), Some("owned"));
        let events = pending
            .finish(FollowupAnswer::Payload(json!({
                "choices":[{"message":{"content":"manual","tool_calls":[
                    {"id":"next","type":"function","function":{"name":"lookup","arguments":"{}"}}
                ]}}]
            })))
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["choices"][0]["delta"]["content"], "manual");
        assert_eq!(
            events[0]["choices"][0]["delta"]["tool_calls"][0]["index"],
            0
        );
        assert_eq!(
            events[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "client"
        );
        assert_eq!(
            events[0]["choices"][0]["delta"]["tool_calls"][1]["index"],
            1
        );
        assert_eq!(events[1]["choices"][0]["finish_reason"], "tool_calls");
        assert!(
            !Value::Array(events)
                .to_string()
                .contains("video_generation")
        );
    }

    #[test]
    fn streaming_chat_without_owned_calls_is_unchanged_and_keeps_other_choices() {
        let mut stream = WireStream::new(WireProtocol::Chat, &routes());
        let event = json!({"choices":[
            {"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"},
            {"delta":{}}
        ]});
        assert!(
            matches!(stream.feed(event.clone()), StreamFeed::Events(events) if events == vec![event])
        );
    }

    #[test]
    fn streaming_messages_reindexes_visible_blocks_and_injects_followup() {
        let mut stream = WireStream::new(WireProtocol::Messages, &routes());
        assert!(stream.matches(&json!({"type":"content_block_start"})));
        let owned = json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"owned","name":"image_generation","input":{}}});
        assert!(matches!(stream.feed(owned), StreamFeed::Events(events) if events.is_empty()));
        let visible = json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}});
        let StreamFeed::Events(events) = stream.feed(visible) else {
            panic!("expected events");
        };
        assert_eq!(events[0]["index"], 0);
        let text_delta = json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}});
        let StreamFeed::Events(events) = stream.feed(text_delta) else {
            panic!("expected events");
        };
        assert_eq!(events[0]["index"], 0);
        let owned_stop = json!({"type":"content_block_stop","index":0});
        assert!(matches!(stream.feed(owned_stop), StreamFeed::Events(events) if events.is_empty()));
        let stop = json!({"type":"content_block_stop","index":1});
        assert_eq!(
            stream.feed(stop),
            StreamFeed::Events(vec![json!({"type":"content_block_stop","index":0})])
        );
        let delta = json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}});
        let (calls, pending) = followup_events(stream.feed(delta));
        assert_eq!(calls[0].id.as_deref(), Some("owned"));
        let events = pending
            .finish(FollowupAnswer::Payload(json!({
                "content": [{"type":"tool_use","id":"next","name":"lookup","input":{"q":"中文"}}]
            })))
            .unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["index"], 1);
        assert_eq!(events[0]["content_block"]["input"], json!({}));
        assert_eq!(
            events[1]["delta"]["partial_json"],
            "{\"q\": \"\\u4e2d\\u6587\"}"
        );
        assert_eq!(events[3]["delta"]["stop_reason"], "tool_use");
        assert_eq!(events[3]["usage"]["output_tokens"], 1);
    }

    #[test]
    fn streaming_messages_text_followup_uses_end_turn_when_no_client_tool_exists() {
        let mut stream = WireStream::new(WireProtocol::Messages, &routes());
        let start = json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"audio_generation"}});
        let StreamFeed::Events(events) = stream.feed(start) else {
            panic!("expected events");
        };
        assert!(events.is_empty());
        let StreamFeed::Events(events) =
            stream.feed(json!({"type":"content_block_stop","index":0}))
        else {
            panic!("expected events");
        };
        assert!(events.is_empty());
        let (_, pending) = followup_events(
            stream.feed(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}})),
        );
        let events = pending
            .finish(FollowupAnswer::Text("manual".into()))
            .unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["content_block"]["type"], "text");
        assert_eq!(events[1]["delta"]["text"], "manual");
        assert_eq!(events[3]["delta"]["stop_reason"], "end_turn");
    }

    #[test]
    fn streaming_gemini_filters_owned_parts_then_merges_followup_at_stop() {
        let mut stream = WireStream::new(WireProtocol::Gemini, &routes());
        let partial = json!({"candidates":[{"content":{"role":"model","parts":[
            {"text":"step"}, {"functionCall":{"name":"video_generation","args":{}}}
        ]},"index":0},{"index":1}]});
        let StreamFeed::Events(events) = stream.feed(partial) else {
            panic!("expected filtered event");
        };
        assert_eq!(
            events[0]["candidates"][0]["content"]["parts"],
            json!([{"text":"step"}])
        );
        assert_eq!(events[0]["candidates"][1]["index"], 1);
        let stop = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}]});
        let (calls, pending) = followup_events(stream.feed(stop));
        assert_eq!(calls[0].name, "video_generation");
        let events = pending
            .finish(FollowupAnswer::Payload(json!({
                "candidates":[{"content":{"parts":[{"functionCall":{"name":"lookup","args":{}}}]}}]
            })))
            .unwrap();
        assert_eq!(events[0]["candidates"][0]["content"]["role"], "model");
        assert_eq!(
            events[0]["candidates"][0]["content"]["parts"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            events[0]["candidates"][0]["content"]["parts"][0]["text"],
            "done"
        );
        assert!(
            !Value::Array(events)
                .to_string()
                .contains("video_generation")
        );
    }

    #[test]
    fn streaming_error_is_forwarded_unchanged_and_ends_adapter() {
        let mut stream = WireStream::new(WireProtocol::Chat, &routes());
        let error = json!({"error":{"message":"upstream failed"},"choices":[]});
        let StreamFeed::Events(events) = stream.feed(error.clone()) else {
            panic!("expected events");
        };
        assert_eq!(events, vec![error.clone()]);
        let after = json!({"choices":[]});
        let StreamFeed::Events(events) = stream.feed(after.clone()) else {
            panic!("expected events");
        };
        assert_eq!(events, vec![after]);
    }

    #[test]
    fn python_json_dumps_matches_default_separators_and_ascii_escaping() {
        assert_eq!(
            python_json_dumps(&json!({"a":[1,true,null],"b":"中"})),
            "{\"a\": [1, true, null], \"b\": \"\\u4e2d\"}"
        );
    }
}
