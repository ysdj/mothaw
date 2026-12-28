//! Read a streamed provider response before committing a non-streaming client request.
use super::{Wire, chat_payload, raw_sse_is_done, sse_separator, with_deadline};
use axum::{body::Bytes, http::StatusCode};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

pub(super) fn prepare(body: &mut Value, wire: Wire) {
    body["stream"] = json!(true);
    if wire == Wire::Chat
        && (body["stream_options"].is_null() || body["stream_options"].is_object())
    {
        body["stream_options"]["include_usage"] = json!(true);
    }
}

fn failure(message: &str) -> Value {
    json!({"error":{"type":"api_error", "message":message}})
}

fn invalid() -> Value {
    failure("Invalid or incomplete upstream stream")
}

fn append(target: &mut Value, value: &Value) -> Result<(), Value> {
    let part = value.as_str().ok_or_else(invalid)?;
    if target.is_null() {
        *target = Value::String(String::new());
    }
    let Value::String(text) = target else {
        return Err(invalid());
    };
    text.push_str(part);
    Ok(())
}

fn extend_fields(target: &mut Value, source: &Value) -> Result<(), Value> {
    if target.is_null() {
        *target = json!({});
    }
    target
        .as_object_mut()
        .ok_or_else(invalid)?
        .extend(source.as_object().ok_or_else(invalid)?.clone());
    Ok(())
}

#[derive(Default)]
struct Messages {
    message: Value,
    open: Option<usize>,
    input: String,
}

impl Messages {
    fn push(&mut self, event: &Value) -> Result<Option<Value>, Value> {
        let index = || {
            event["index"]
                .as_u64()
                .map(|i| i as usize)
                .ok_or_else(invalid)
        };
        match event["type"].as_str() {
            Some("message_start") if self.message.is_null() => {
                self.message = event["message"].clone();
                if !self.message["content"].is_array() {
                    return Err(invalid());
                }
            }
            Some("content_block_start") if self.open.is_none() => {
                let blocks = self.message["content"].as_array_mut().ok_or_else(invalid)?;
                if index()? != blocks.len() || !event["content_block"].is_object() {
                    return Err(invalid());
                }
                self.open = Some(blocks.len());
                blocks.push(event["content_block"].clone());
            }
            Some("content_block_delta") if self.open == Some(index()?) => {
                let block = &mut self.message["content"][index()?];
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("input_json_delta") => self
                        .input
                        .push_str(delta["partial_json"].as_str().ok_or_else(invalid)?),
                    Some("citations_delta") => {
                        if block["citations"].is_null() {
                            block["citations"] = json!([]);
                        }
                        block["citations"]
                            .as_array_mut()
                            .ok_or_else(invalid)?
                            .push(delta["citation"].clone());
                    }
                    Some("text_delta" | "thinking_delta" | "signature_delta") => {
                        let key = delta["type"].as_str().unwrap().trim_end_matches("_delta");
                        append(&mut block[key], &delta[key])?;
                    }
                    _ => return Err(invalid()),
                }
            }
            Some("content_block_stop") if self.open == Some(index()?) => {
                if !self.input.is_empty() {
                    self.message["content"][index()?]["input"] =
                        serde_json::from_str(&self.input).map_err(|_| invalid())?;
                    self.input.clear();
                }
                self.open = None;
            }
            Some("message_delta") if self.open.is_none() && self.message.is_object() => {
                extend_fields(&mut self.message, &event["delta"])?;
                if event["usage"].is_object() {
                    extend_fields(&mut self.message["usage"], &event["usage"])?;
                }
            }
            Some("message_stop")
                if self.open.is_none() && self.message["stop_reason"].is_string() =>
            {
                return Ok(Some(self.message.take()));
            }
            Some("ping") => (),
            _ => return Err(invalid()),
        }
        Ok(None)
    }
}

#[derive(Default)]
struct Chat {
    metadata: Value,
    choices: BTreeMap<u64, Value>,
}

fn merge_delta(target: &mut Value, delta: &Value) -> Result<(), Value> {
    for (key, value) in delta.as_object().ok_or_else(invalid)? {
        if value.is_null() || key == "index" {
            continue;
        }
        match key.as_str() {
            "tool_calls" => {
                if target[key].is_null() {
                    target[key] = json!([]);
                }
                let calls = target[key].as_array_mut().ok_or_else(invalid)?;
                for call in value.as_array().ok_or_else(invalid)? {
                    let i = call["index"].as_u64().unwrap_or_default() as usize;
                    if i == calls.len() {
                        calls.push(json!({}));
                    }
                    merge_delta(calls.get_mut(i).ok_or_else(invalid)?, call)?;
                }
            }
            "function" | "function_call" | "custom" => merge_delta(&mut target[key], value)?,
            "content" | "refusal" | "reasoning" | "reasoning_content" | "arguments" | "name"
            | "input"
                if value.is_string() =>
            {
                append(&mut target[key], value)?
            }
            _ if value.is_array() => {
                if target[key].is_null() {
                    target[key] = json!([]);
                }
                target[key]
                    .as_array_mut()
                    .ok_or_else(invalid)?
                    .extend(value.as_array().unwrap().iter().cloned());
            }
            _ => target[key] = value.clone(),
        }
    }
    Ok(())
}

impl Chat {
    fn push(&mut self, frame: &Value) -> Result<(), Value> {
        for (key, value) in frame.as_object().ok_or_else(invalid)? {
            if key != "choices" && !value.is_null() {
                self.metadata[key] = value.clone();
            }
        }
        for part in frame["choices"].as_array().ok_or_else(invalid)? {
            let index = part["index"].as_u64().unwrap_or_default();
            let choice = self.choices.entry(index).or_insert_with(
                || json!({"index":index,"message":{"role":"assistant","content":null}}),
            );
            if !part["delta"].is_null() {
                merge_delta(&mut choice["message"], &part["delta"])?;
            }
            if !part["logprobs"].is_null() {
                merge_delta(&mut choice["logprobs"], &part["logprobs"])?;
            }
            if !part["finish_reason"].is_null() {
                choice["finish_reason"] = part["finish_reason"].clone();
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Value, Value> {
        if self.choices.is_empty()
            || self
                .choices
                .values()
                .any(|c| !c["finish_reason"].is_string())
        {
            return Err(invalid());
        }
        self.metadata["object"] = json!("chat.completion");
        self.metadata["choices"] = Value::Array(self.choices.into_values().collect());
        Ok(self.metadata)
    }
}

fn as_bytes(value: Value) -> Bytes {
    Bytes::from(value.to_string())
}

pub(super) async fn read(
    response: &mut reqwest::Response,
    wire: Wire,
    mut deadline: Option<Instant>,
    idle: Option<Duration>,
    attempt: &super::request_log::Attempt,
) -> Result<Bytes, (StatusCode, Bytes)> {
    let bad = |error| (StatusCode::BAD_GATEWAY, as_bytes(error));
    let timeout = || {
        (
            StatusCode::GATEWAY_TIMEOUT,
            as_bytes(failure("Upstream stream timeout")),
        )
    };
    let mut pending = Vec::new();
    let mut messages = Messages::default();
    let mut chat = Chat::default();
    loop {
        let chunk = with_deadline(deadline, response.chunk())
            .await
            .map_err(|_| timeout())?
            .map_err(|err| {
                if err.is_timeout() {
                    timeout()
                } else {
                    bad(invalid())
                }
            })?
            .ok_or_else(|| bad(invalid()))?;
        pending.extend_from_slice(&chunk);
        let mut start = 0;
        while let Some((size, separator)) = sse_separator(&pending[start..]) {
            let frame = &pending[start..start + size];
            start += size + separator;
            if raw_sse_is_done(frame) && wire == Wire::Chat {
                return chat.finish().map(as_bytes).map_err(bad);
            }
            if !super::stream::has_data(frame) {
                continue;
            }
            let event = chat_payload(frame).ok_or_else(|| bad(invalid()))?;
            if !event["error"].is_null() || event["type"] == "error" {
                return Err(bad(event));
            }
            if event["type"] == "ping" {
                continue;
            }
            let progress = match wire {
                Wire::Chat => {
                    chat.push(&event).map_err(bad)?;
                    super::meaningful_chat_frame(frame)
                }
                Wire::Messages => {
                    if let Some(message) = messages.push(&event).map_err(bad)? {
                        return Ok(as_bytes(message));
                    }
                    !super::hedge::messages_opening(frame)
                }
                Wire::Responses => match event["type"].as_str() {
                    Some("response.failed" | "response.cancelled") => {
                        return Err(bad(event["response"].clone()));
                    }
                    Some("response.completed" | "response.incomplete")
                        if event["response"].is_object() =>
                    {
                        if !event["response"]["error"].is_null() {
                            return Err(bad(event["response"].clone()));
                        }
                        return Ok(as_bytes(event["response"].clone()));
                    }
                    Some(tag) => tag.ends_with(".delta") || tag == "response.output_item.done",
                    None => false,
                },
                _ => return Err(bad(invalid())),
            };
            if progress {
                attempt.collecting();
                deadline = idle.map(|gap| Instant::now() + gap);
            }
        }
        pending.drain(..start);
    }
}
