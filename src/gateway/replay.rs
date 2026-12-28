use crate::responses_request::REPLAY_REASONING_ELIDED_KEY;
use crate::runtime::Runtime;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const ENABLED: &str = "YOUNG_ROUTER_REPLAY_REASONING_ELISION_ENABLED";
const KEEP: &str = "YOUNG_ROUTER_REPLAY_REASONING_ELISION_KEEP";

pub(super) fn enabled(settings: &Runtime) -> bool {
    settings.get(ENABLED).is_none_or(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    })
}

pub(super) fn keep(settings: &Runtime) -> usize {
    settings
        .get(KEEP)
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(8)
}

pub(super) fn elide_reasoning_items(
    items: &[Value],
    keep: usize,
    allow_signed: bool,
) -> Option<Vec<Value>> {
    let candidates = if allow_signed {
        items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (item["type"] == "reasoning").then_some(index))
            .collect::<Vec<_>>()
    } else {
        let prefix_end = immutable_replay_prefix_end(items);
        (prefix_end..items.len())
            .filter(|index| items[*index]["type"] == "reasoning")
            .collect::<Vec<_>>()
    };
    let remove = candidates.len().saturating_sub(keep);
    if remove == 0 {
        return None;
    }
    let mut rewritten = items.to_vec();
    for index in candidates.into_iter().take(remove).rev() {
        rewritten.remove(index);
    }
    Some(rewritten)
}

pub(super) fn elide_reasoning(body: &Value, keep: usize) -> Option<Value> {
    let items = body.get("input")?.as_array()?;
    let rewritten = elide_reasoning_items(items, keep, true)?;
    let mut updated = body.clone();
    updated["input"] = Value::Array(rewritten);
    Some(updated)
}

/// Port of `_responses_reasoning_elision_fallback_kwargs`: one refusal-triggered
/// retry with the oldest reasoning items removed.  The caller passes whether
/// the feature is enabled because the runtime setting lives in the gateway.
pub(super) fn reasoning_elision_fallback(
    body: &Value,
    keep: usize,
    enabled: bool,
    item_limit_refusal: bool,
    context_size_refusal: bool,
) -> Option<Value> {
    if !enabled || body.get(REPLAY_REASONING_ELIDED_KEY).is_some() {
        return None;
    }
    if !item_limit_refusal && !context_size_refusal {
        return None;
    }
    let mut retry = elide_reasoning(body, keep)?;
    let object = retry.as_object_mut()?;
    object.insert(REPLAY_REASONING_ELIDED_KEY.into(), Value::Bool(true));
    for container in ["litellm_metadata", "metadata"] {
        if let Some(metadata) = object.get_mut(container).and_then(Value::as_object_mut) {
            metadata.remove(crate::responses_request::REPLAY_PAYLOAD_BYTES_METADATA_KEY);
        }
    }
    Some(retry)
}

fn replay_state_path(settings: &Runtime) -> PathBuf {
    crate::runtime_store::state::replay_shortening_path().unwrap_or_else(|| {
        settings
            .directory()
            .join(".litellm-runtime/replay-shortening.json")
    })
}

fn replay_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn replay_key(session: Option<&str>, model_group: &str) -> Option<String> {
    crate::runtime_store::state::replay_session_key(session?, model_group)
}

/// The next request from a thread a route already refused as too large reads
/// this shared ladder entry before dispatch.  The mark survives a different
/// worker serving the reconnect because it is kept beside the cooldown file.
pub(super) fn session_shortening(
    settings: &Runtime,
    session: Option<&str>,
    model_group: &str,
) -> Option<(usize, Option<usize>)> {
    let key = replay_key(session, model_group)?;
    crate::runtime_store::state::session_replay_shortening(
        &replay_state_path(settings),
        &key,
        replay_now(),
        keep(settings),
    )
    .ok()
    .flatten()
}

pub(super) fn remember_too_large(settings: &Runtime, session: Option<&str>, model_group: &str) {
    let Some(key) = replay_key(session, model_group) else {
        return;
    };
    let _ = crate::runtime_store::state::remember_replay_too_large(
        &replay_state_path(settings),
        &key,
        replay_now(),
        keep(settings),
    );
}

pub(super) fn forget_too_large(settings: &Runtime, session: Option<&str>, model_group: &str) {
    let Some(key) = replay_key(session, model_group) else {
        return;
    };
    let _ =
        crate::runtime_store::state::forget_replay_too_large(&replay_state_path(settings), &key);
}

pub(super) fn value_has_encrypted_content(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
                || fields.values().any(value_has_encrypted_content)
        }
        Value::Array(values) => values.iter().any(value_has_encrypted_content),
        _ => false,
    }
}

pub(super) fn immutable_replay_prefix_end(items: &[Value]) -> usize {
    items
        .iter()
        .rposition(value_has_encrypted_content)
        .map_or(0, |index| index + 1)
}

/// Drop complete old turns after the initial task and the signed replay
/// prefix.  A cut beginning at a user message must not separate a tool call
/// from a late tool output carrying the same call id.
pub(super) fn elide_history(body: &Value, target_items: usize) -> Option<Value> {
    if target_items == 0 {
        return None;
    }
    let items = body.get("input")?.as_array()?;
    if items.len() <= target_items {
        return None;
    }
    let authors = HashSet::new();
    let user_indexes: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            super::codex_contract::user_message_starts_turn(item, &authors).then_some(index)
        })
        .collect();
    if user_indexes.len() < 2 {
        return None;
    }
    let prefix_end = (user_indexes[0] + 1).max(immutable_replay_prefix_end(items));
    if prefix_end >= target_items {
        return None;
    }
    let mut pairs: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        let kind = item["type"].as_str().unwrap_or_default();
        if let Some(call_id) = item["call_id"].as_str()
            && kind.contains("_call")
        {
            pairs.entry(call_id.to_owned()).or_default().push(index);
        }
    }
    let earliest = items.len() + prefix_end - target_items;
    for start in user_indexes.into_iter().skip(1) {
        if start <= prefix_end || start < earliest {
            continue;
        }
        if pairs.values().any(|indices| {
            indices.len() > 1
                && (indices[0] < prefix_end || indices.last().is_some_and(|index| *index >= start))
                && indices
                    .iter()
                    .any(|index| prefix_end <= *index && *index < start)
        }) {
            continue;
        }
        let mut shortened = items[..prefix_end].to_vec();
        shortened.extend_from_slice(&items[start..]);
        let mut updated = body.clone();
        updated["input"] = Value::Array(shortened);
        return Some(updated);
    }
    None
}

pub(super) fn apply_session_shortening(
    body: &Value,
    keep_reasoning: usize,
    target_items: Option<usize>,
) -> Option<Value> {
    let mut updated = elide_reasoning(body, keep_reasoning);
    if let Some(target) = target_items {
        let candidate = updated.as_ref().unwrap_or(body);
        if let Some(shortened) = elide_history(candidate, target) {
            updated = Some(shortened);
        }
    }
    updated
}

pub(super) fn replay_is_heavy(body: &Value) -> bool {
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return false;
    };
    if items.len() >= 2000 {
        return true;
    }
    items
        .iter()
        .filter(|item| item["type"] == "reasoning")
        .count()
        > 100
}

pub(super) fn refusal_body(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    [
        "maximum context length",
        "context_length_exceeded",
        "context window",
        "too many input items",
        "input item limit",
        "too long",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum StartFrame {
    Continue,
    Released,
    Visible,
    OpeningSummary,
    ItemCap,
    EmptyTerminal,
    ContextSizeError,
}

/// The outer start-buffer boundary from
/// `_yield_start_buffered_stream_with_error_fallback`.
///
/// The context-truncation wrapper can release its own 20-frame guard earlier,
/// but a native Responses stream still holds the trace boundary until the
/// first visible answer, public reasoning delta, or completed event.  A
/// non-Responses stream releases on the twentieth chunk.
#[derive(Default)]
pub(super) struct StartBufferTrace {
    buffered_chunks: usize,
    buffered_types: Vec<String>,
    answer_started: bool,
    thinking_seen: bool,
    released: bool,
}

impl StartBufferTrace {
    pub(super) fn released(&self) -> bool {
        self.released
    }

    pub(super) fn observe(
        &mut self,
        event: Option<&Value>,
        wire: super::super::wire::Wire,
        client_wire: super::super::wire::Wire,
        allow_reasoning: bool,
        output_budget: Option<u64>,
    ) -> Option<Value> {
        self.observe_events(
            std::iter::once(event),
            wire,
            client_wire,
            allow_reasoning,
            output_budget,
        )
    }

    pub(super) fn observe_chunk(
        &mut self,
        events: &[Value],
        wire: super::super::wire::Wire,
        client_wire: super::super::wire::Wire,
        allow_reasoning: bool,
        output_budget: Option<u64>,
    ) -> Option<Value> {
        self.observe_events(
            events.iter().map(Some),
            wire,
            client_wire,
            allow_reasoning,
            output_budget,
        )
    }

    fn observe_events<'a>(
        &mut self,
        events: impl IntoIterator<Item = Option<&'a Value>>,
        wire: super::super::wire::Wire,
        client_wire: super::super::wire::Wire,
        allow_reasoning: bool,
        output_budget: Option<u64>,
    ) -> Option<Value> {
        if self.released {
            return None;
        }
        let responses_stream = client_wire == super::super::wire::Wire::Responses;
        let mut kind = String::new();
        let mut responses_completed = false;
        for event in events {
            let converted = if wire == super::super::wire::Wire::Responses
                && responses_stream
                && event.is_some_and(|event| {
                    super::responses_terminal::is_incomplete_terminal(event)
                        && super::responses_terminal::is_output_limit_reason(
                            &super::responses_terminal::incomplete_terminal_reason(event),
                        )
                        && !super::responses_terminal::stopped_below_client_budget(
                            event,
                            output_budget,
                        )
                        && super::responses_terminal::response_carries_client_output(
                            &event["response"],
                        )
                }) {
                let mut completed = event.unwrap().clone();
                completed["type"] = "response.completed".into();
                completed["response"]["status"] = "completed".into();
                if let Some(response) = completed["response"].as_object_mut() {
                    response.remove("incomplete_details");
                }
                Some(completed)
            } else {
                None
            };
            let event = converted.as_ref().or(event);
            if let Some(event) = event {
                let event_kind = event["type"].as_str().unwrap_or_default();
                if !event_kind.is_empty() {
                    kind = event_kind.to_owned();
                }
                self.thinking_seen |= start_buffer_public_reasoning(event, allow_reasoning);
                self.answer_started |= start_buffer_visible_output(event, wire);
                if responses_stream && super::responses_terminal::is_completed_event(event) {
                    responses_completed = true;
                    self.answer_started |= completed_has_usable_output(event);
                }
            }
        }
        self.buffered_chunks += 1;
        if self.buffered_types.len() < 12 && !self.buffered_types.contains(&kind) {
            self.buffered_types.push(kind.clone());
        }
        if self.answer_started
            || self.thinking_seen
            || responses_completed
            || (self.buffered_chunks >= 20 && !responses_stream)
        {
            self.released = true;
            return Some(json!({
                "released_by": kind,
                "buffered_chunks": self.buffered_chunks,
                "buffered_types": self.buffered_types,
                "answer_started": self.answer_started,
                "thinking_seen": self.thinking_seen,
            }));
        }
        None
    }
}

fn start_buffer_public_reasoning(value: &Value, allow_reasoning: bool) -> bool {
    let kind = value["type"].as_str().unwrap_or_default();
    if kind.starts_with("response.reasoning_summary_") {
        return value["delta"]
            .as_str()
            .is_some_and(|delta| !delta.trim().is_empty())
            || value["delta"]["thinking"]
                .as_str()
                .is_some_and(|thinking| !thinking.trim().is_empty());
    }
    if kind == "response.reasoning_text.delta" {
        return allow_reasoning
            && value["delta"]
                .as_str()
                .is_some_and(|delta| !delta.trim().is_empty());
    }
    if value["delta"]["thinking"]
        .as_str()
        .is_some_and(|thinking| !thinking.trim().is_empty())
    {
        return true;
    }
    value["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            ["reasoning_content", "reasoning"].into_iter().any(|key| {
                choice["delta"][key]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            })
        })
    })
}

fn start_buffer_visible_output(value: &Value, wire: super::super::wire::Wire) -> bool {
    let kind = value["type"].as_str().unwrap_or_default();
    if kind.contains("reasoning") {
        return false;
    }
    if matches!(
        kind,
        "response.output_text.delta" | "response.refusal.delta"
    ) {
        return value["delta"]
            .as_str()
            .is_some_and(|delta| !delta.trim().is_empty());
    }
    if matches!(
        kind,
        "response.output_text.done"
            | "response.refusal.done"
            | "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.custom_tool_call_input.delta"
            | "response.custom_tool_call_input.done"
    ) {
        return ["delta", "text", "arguments", "input"]
            .into_iter()
            .filter_map(|key| value[key].as_str())
            .any(|text| !text.trim().is_empty())
            || kind.contains("function_call")
            || kind.contains("custom_tool_call");
    }
    if matches!(
        kind,
        "response.output_item.added" | "response.output_item.done"
    ) {
        let item = &value["item"];
        return item["type"] != "reasoning"
            && item["type"] != ""
            && (item["type"] != "message" || output_item_has_usable_output(item));
    }
    if super::responses_terminal::is_incomplete_terminal(value) {
        return false;
    }
    if super::responses_terminal::is_completed_event(value) {
        return completed_has_usable_output(value);
    }
    if kind.contains("tool_call") || kind.contains("function_call") {
        return true;
    }
    if wire == super::super::wire::Wire::Chat {
        return value["choices"].as_array().is_some_and(|choices| {
            choices.iter().any(|choice| {
                ["content", "refusal", "text"].into_iter().any(|key| {
                    choice["delta"][key]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty())
                }) || choice["delta"]["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                    || choice["delta"]["function_call"].is_object()
            })
        });
    }
    if wire == super::super::wire::Wire::Messages {
        if kind == "content_block_start" && value["content_block"]["type"] == "tool_use" {
            return true;
        }
        return kind == "content_block_delta"
            && ["text", "partial_json"].into_iter().any(|key| {
                value["delta"][key]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            });
    }
    false
}

pub(super) fn frame_json(frame: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(frame).ok()?;
    let mut event = "";
    let mut data = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.trim_start());
        }
    }
    if data.is_empty() {
        return None;
    }
    let mut value: Value = serde_json::from_str(&data.join("\n")).ok()?;
    if value["type"].is_string() {
        return Some(value);
    }
    if !event.is_empty()
        && value
            .as_object()
            .is_some_and(|value| value.contains_key("response"))
    {
        value["type"] = event.into();
        return Some(value);
    }
    Some(json!({"type": event, "response": value}))
}

pub(super) fn output_item_has_usable_output(item: &Value) -> bool {
    match item["type"].as_str().unwrap_or_default() {
        "reasoning" => false,
        "message" => item["content"].as_array().is_some_and(|content| {
            content.iter().any(|part| {
                [
                    part["text"].as_str(),
                    part["output_text"].as_str(),
                    part["refusal"].as_str(),
                ]
                .into_iter()
                .flatten()
                .any(|text| !text.trim().is_empty())
            })
        }),
        "" => false,
        _ => true,
    }
}

pub(super) fn completed_has_usable_output(event: &Value) -> bool {
    event["response"]["output_text"]
        .as_str()
        .is_some_and(|text| !text.trim().is_empty())
        || event["response"]["output"]
            .as_array()
            .is_some_and(|output| output.iter().any(output_item_has_usable_output))
}

pub(super) fn allows_public_reasoning(body: &Value) -> bool {
    let summary = if body["reasoning"].is_object() {
        body["reasoning"]["summary"].as_str()
    } else {
        body["model_reasoning_summary"].as_str()
    }
    .map(str::trim)
    .filter(|summary| !summary.is_empty());
    summary.is_some_and(|summary| {
        !matches!(
            summary.to_ascii_lowercase().as_str(),
            "none" | "off" | "null" | "false"
        )
    })
}

pub(super) fn public_reasoning_frame(frame: &[u8], allow: bool) -> Option<Vec<u8>> {
    let Some(mut event) = frame_json(frame) else {
        return Some(frame.to_vec());
    };
    let kind = event["type"].as_str().unwrap_or_default().to_owned();
    let mut changed = false;
    if kind == "response.reasoning_text.delta" {
        return None;
    }
    if allow {
        return Some(frame.to_vec());
    }
    if kind.starts_with("response.reasoning") {
        return None;
    }
    if matches!(
        kind.as_str(),
        "response.output_item.added" | "response.output_item.done"
    ) && event["item"]["type"] == "reasoning"
    {
        let has_summary = event["item"]["summary"]
            .as_array()
            .is_some_and(|summary| !summary.is_empty());
        if has_summary {
            return None;
        }
        if let Some(item) = event["item"].as_object_mut() {
            changed = item.remove("content").is_some();
        }
    }
    if super::responses_terminal::is_completed_event(&event)
        && let Some(output) = event["response"]["output"].as_array_mut()
    {
        let original_len = output.len();
        output.retain(|item| {
            item["type"] != "reasoning"
                || !item["summary"]
                    .as_array()
                    .is_some_and(|summary| !summary.is_empty())
        });
        changed = output.len() != original_len;
        for item in output.iter_mut().filter(|item| item["type"] == "reasoning") {
            if let Some(item) = item.as_object_mut() {
                changed |= item.remove("content").is_some();
            }
        }
    }
    if !changed {
        return Some(frame.to_vec());
    }
    let mut result = String::new();
    for line in String::from_utf8_lossy(frame).lines() {
        if line.starts_with("event:") {
            result.push_str(line);
            result.push('\n');
        }
    }
    result.push_str("data: ");
    result.push_str(&event.to_string());
    Some(result.into_bytes())
}

#[cfg(test)]
pub(super) fn responses_start_frame(frame: &[u8], allow_reasoning: bool) -> StartFrame {
    responses_start_frame_for(frame, allow_reasoning, true, false)
}

pub(super) fn responses_start_frame_for(
    frame: &[u8],
    allow_reasoning: bool,
    require_visible_output: bool,
    guard_summary: bool,
) -> StartFrame {
    let Some(value) = frame_json(frame) else {
        return StartFrame::Continue;
    };
    if super::responses_terminal::is_completed_event(&value) {
        if require_visible_output && !completed_has_usable_output(&value) {
            if allow_reasoning
                && value["response"]["output"]
                    .as_array()
                    .is_some_and(|output| output.iter().any(|item| item["type"] == "reasoning"))
            {
                return StartFrame::Visible;
            }
            return StartFrame::EmptyTerminal;
        }
        return StartFrame::Visible;
    }
    match value["type"].as_str().unwrap_or_default() {
        "response.failed" | "response.cancelled" => {
            if let Some(error) = super::streaming_recovery::stream_chunk_error(&value)
                && super::streaming_recovery::stream_chunk_error_context_size(&error)
                && error.reason != "upstream-truncated-stream"
            {
                return StartFrame::ContextSizeError;
            }
            StartFrame::Visible
        }
        "response.reasoning_summary_text.delta" if guard_summary => StartFrame::OpeningSummary,
        "response.created"
        | "response.in_progress"
        | "response.metadata"
        | "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done"
        | "response.reasoning_summary_text.done"
        | "response.reasoning_text.done" => StartFrame::Continue,
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta"
            if !allow_reasoning || value["delta"].as_str().is_none_or(str::is_empty) =>
        {
            StartFrame::Continue
        }
        "response.output_item.added" | "response.output_item.done"
            if value["item"]["type"] == "reasoning" =>
        {
            if allow_reasoning && value["type"] == "response.output_item.done" {
                StartFrame::Visible
            } else {
                StartFrame::Continue
            }
        }
        "response.output_item.added" | "response.output_item.done"
            if value["item"]["type"] == "message"
                && !output_item_has_usable_output(&value["item"]) =>
        {
            StartFrame::Continue
        }
        "response.output_text.delta" | "response.refusal.delta"
            if require_visible_output
                && value["delta"]
                    .as_str()
                    .is_some_and(|text| text.trim().is_empty()) =>
        {
            StartFrame::Continue
        }
        "response.incomplete"
            if matches!(
                value["response"]["incomplete_details"]["reason"].as_str(),
                Some(
                    "max_messages"
                        | "max_input_items"
                        | "max_items"
                        | "too_many_messages"
                        | "too_many_items"
                )
            ) =>
        {
            StartFrame::ItemCap
        }
        "response.incomplete" => {
            if let Some(error) = super::streaming_recovery::stream_chunk_error(&value)
                && super::streaming_recovery::stream_chunk_error_context_size(&error)
                && error.reason != "upstream-truncated-stream"
            {
                return StartFrame::ContextSizeError;
            }
            StartFrame::Visible
        }
        "error" => {
            if let Some(error) = super::streaming_recovery::stream_chunk_error(&value)
                && super::streaming_recovery::stream_chunk_error_context_size(&error)
                && error.reason != "upstream-truncated-stream"
            {
                return StartFrame::ContextSizeError;
            }
            StartFrame::Visible
        }
        _ => StartFrame::Visible,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn removes_only_the_oldest_plain_reasoning_items() {
        let body = json!({
            "input":[
                {"type":"reasoning","id":"rs_0"},
                {"type":"message","role":"user","content":"one"},
                {"type":"function_call","call_id":"c1"},
                {"type":"function_call_output","call_id":"c1","output":"ok"},
                {"type":"reasoning","id":"rs_1","encrypted_content":"opaque"},
                {"type":"message","role":"assistant","content":"two"},
                {"type":"reasoning","id":"rs_2"},
                {"type":"message","role":"user","content":"three"},
                {"type":"reasoning","id":"rs_3"}
            ]
        });
        let updated = elide_reasoning(&body, 2).unwrap();
        assert_eq!(
            updated["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["rs_2", "rs_3"]
        );
        assert_eq!(updated["input"].as_array().unwrap().len(), 7);
        assert_eq!(body["input"].as_array().unwrap().len(), 9);
        assert!(elide_reasoning(&body, 4).is_none());
    }

    #[test]
    fn reasoning_elision_fallback_matches_the_one_shot_contract() {
        let mut request = json!({
            "model": "default-chat",
            "input": [],
            "stream": true,
            "litellm_metadata": {"request_id": "req-elide"},
            "metadata": {"trace": "m"}
        });
        for index in 0..12 {
            request["input"].as_array_mut().unwrap().push(json!({
                "type": "reasoning", "id": format!("rs_{index}"), "encrypted_content": "opaque"
            }));
        }
        let retry = reasoning_elision_fallback(&request, 8, true, false, true).unwrap();
        assert_eq!(retry[REPLAY_REASONING_ELIDED_KEY], true);
        assert_eq!(retry["input"].as_array().unwrap().len(), 8);
        assert!(
            retry["litellm_metadata"]
                .get(crate::responses_request::REPLAY_PAYLOAD_BYTES_METADATA_KEY)
                .is_none()
        );
        assert!(reasoning_elision_fallback(&retry, 8, true, false, true).is_none());
        assert!(reasoning_elision_fallback(&request, 8, false, false, true).is_none());
        assert!(reasoning_elision_fallback(&request, 8, true, false, false).is_none());
        assert!(reasoning_elision_fallback(&json!({"input": []}), 8, true, true, false).is_none());
    }

    #[test]
    fn elide_reasoning_items_preserves_the_encrypted_prefix() {
        let mut items = Vec::new();
        for index in 0..12 {
            items.push(json!({"role": "user", "content": format!("turn {index}")}));
            items.push(json!({"type": "reasoning", "id": format!("rs_{index}"), "summary": []}));
            items.push(json!({"type": "function_call", "call_id": format!("call_{index}")}));
            items.push(json!({"type": "function_call_output", "call_id": format!("call_{index}")}));
        }
        for item in items.iter_mut().filter(|item| item["type"] == "reasoning") {
            item["encrypted_content"] = json!("opaque");
        }
        assert!(elide_reasoning_items(&items, 2, false).is_none());
        for item in items
            .iter_mut()
            .filter(|item| item["type"] == "reasoning")
            .skip(3)
        {
            item.as_object_mut().unwrap().remove("encrypted_content");
        }
        let elided = elide_reasoning_items(&items, 2, false).unwrap();
        assert_eq!(
            elided
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["rs_0", "rs_1", "rs_2", "rs_10", "rs_11"]
        );
    }

    #[test]
    fn history_shortening_keeps_the_signed_prefix_and_complete_tool_turns() {
        let body = json!({"input":[
            {"role":"user","content":"task"},
            {"type":"reasoning","content":"part of the prefix"},
            {"type":"compaction","encrypted_content":"opaque"},
            {"role":"user","content":"old turn"},
            {"type":"function_call","call_id":"delayed"},
            {"role":"user","content":"next turn"},
            {"type":"function_call_output","call_id":"delayed","output":"result"},
            {"role":"user","content":"newest turn"}
        ]});
        let shortened = elide_history(&body, 6).unwrap();
        let items = shortened["input"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0]["content"], "task");
        assert_eq!(items[2]["type"], "compaction");
        assert_eq!(items[3]["content"], "newest turn");
        assert!(elide_history(&body, 3).is_none());
    }

    #[test]
    fn session_ladder_combines_reasoning_and_whole_turn_shortening() {
        let mut items = vec![json!({"role":"user","content":"task"})];
        for turn in 0..6 {
            items.push(json!({"role":"user","content":format!("turn {turn}")}));
            for index in 0..3 {
                items.push(json!({"type":"function_call","call_id":format!("c{turn}_{index}")}));
                items.push(
                    json!({"type":"function_call_output","call_id":format!("c{turn}_{index}")}),
                );
            }
        }
        let body = json!({"input":items});
        assert_eq!(body["input"].as_array().unwrap().len(), 43);
        let shortened = apply_session_shortening(&body, 8, Some(30)).unwrap();
        assert!(shortened["input"].as_array().unwrap().len() <= 30);
    }

    #[test]
    fn responses_start_buffer_waits_for_output_and_names_item_caps() {
        assert_eq!(
            responses_start_frame(
                b"event: response.created\ndata: {\"type\":\"response.created\"}\n",
                false
            ),
            StartFrame::Continue
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\"}}\n",
                false
            ),
            StartFrame::Continue
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"private thought\"}\n",
                false
            ),
            StartFrame::Continue
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"visible thought\"}\n",
                true
            ),
            StartFrame::Visible
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"reasoning\"}]}}\n",
                true
            ),
            StartFrame::Visible
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n",
                false
            ),
            StartFrame::EmptyTerminal
        );
        assert_eq!(
            responses_start_frame(
                b"event: response\r\ndata: {\"type\":\"response\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"legacy\"}]}]}}\r\n\r\n",
                true
            ),
            StartFrame::Visible
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n",
                true
            ),
            StartFrame::EmptyTerminal
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"   \"}\n",
                false
            ),
            StartFrame::Continue
        );
        assert!(!completed_has_usable_output(&json!({
            "type":"response.completed",
            "response":{"output":[{"type":"message","content":[{"type":"output_text","text":"   "}]}]}
        })));
        assert!(completed_has_usable_output(&json!({
            "type":"response.completed",
            "response":{"output":[{"type":"function_call","name":"lookup","arguments":"{}"}]}
        })));
        assert!(completed_has_usable_output(&json!({
            "type":"response.completed",
            "response":{"output_text":"answer"}
        })));
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n",
                false
            ),
            StartFrame::Visible
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"error\",\"error\":{\"message\":\"maximum context length exceeded\",\"type\":\"invalid_request_error\"}}\n",
                false
            ),
            StartFrame::ContextSizeError
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_messages\"}}}\n",
                false
            ),
            StartFrame::ItemCap
        );
        assert_eq!(
            responses_start_frame(
                b"data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n",
                false
            ),
            StartFrame::Visible
        );
    }

    #[test]
    fn start_buffer_trace_waits_past_the_context_wrapper_boundary_for_responses() {
        let wire = crate::wire::Wire::Responses;
        let mut trace = StartBufferTrace::default();
        let created = json!({"type": "response.created"});
        assert!(
            trace
                .observe(Some(&created), wire, wire, false, None)
                .is_none()
        );
        let metadata = json!({"type": "response.metadata"});
        for _ in 0..19 {
            assert!(
                trace
                    .observe(Some(&metadata), wire, wire, false, None)
                    .is_none()
            );
        }
        assert!(!trace.released());
        assert_eq!(
            trace
                .observe(
                    Some(&json!({
                        "type": "response.output_text.delta",
                        "delta": "answer",
                    })),
                    wire,
                    wire,
                    false,
                    None,
                )
                .unwrap(),
            json!({
                "released_by": "response.output_text.delta",
                "buffered_chunks": 21,
                "buffered_types": [
                    "response.created",
                    "response.metadata",
                    "response.output_text.delta",
                ],
                "answer_started": true,
                "thinking_seen": false,
            })
        );
        assert!(trace.released());
        assert!(
            trace
                .observe(Some(&metadata), wire, wire, false, None)
                .is_none()
        );

        let mut thinking = StartBufferTrace::default();
        assert!(
            thinking
                .observe(Some(&created), wire, wire, false, None)
                .is_none()
        );
        assert_eq!(
            thinking
                .observe(
                    Some(&json!({
                        "type": "response.reasoning_summary_text.delta",
                        "delta": "visible thought",
                    })),
                    wire,
                    wire,
                    false,
                    None,
                )
                .unwrap(),
            json!({
                "released_by": "response.reasoning_summary_text.delta",
                "buffered_chunks": 2,
                "buffered_types": [
                    "response.created",
                    "response.reasoning_summary_text.delta",
                ],
                "answer_started": false,
                "thinking_seen": true,
            })
        );

        let mut completed = StartBufferTrace::default();
        let release = completed
            .observe(
                Some(&json!({
                    "type": "response.completed",
                    "response": {
                        "output": [{"type": "reasoning", "summary": []}],
                    },
                })),
                wire,
                wire,
                true,
                None,
            )
            .unwrap();
        assert_eq!(release["answer_started"], false);
        assert_eq!(release["released_by"], "response.completed");

        let mut output_limit = StartBufferTrace::default();
        let incomplete = json!({
            "type": "response.incomplete",
            "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "partial answer"}],
                }],
            },
        });
        let release = output_limit
            .observe(Some(&incomplete), wire, wire, false, None)
            .unwrap();
        assert_eq!(release["released_by"], "response.completed");
        assert_eq!(release["buffered_types"], json!(["response.completed"]));
        assert_eq!(release["answer_started"], true);

        let mut below_budget = StartBufferTrace::default();
        let mut below_budget_incomplete = incomplete.clone();
        below_budget_incomplete["response"]["usage"] = json!({"output_tokens": 10});
        assert!(
            below_budget
                .observe(
                    Some(&below_budget_incomplete),
                    wire,
                    wire,
                    false,
                    Some(1000),
                )
                .is_none()
        );

        let mut chat = StartBufferTrace::default();
        let chat_wire = crate::wire::Wire::Chat;
        let chunk = json!({
            "choices": [{"delta": {"role": "assistant"}}],
        });
        for _ in 0..19 {
            assert!(
                chat.observe(Some(&chunk), chat_wire, chat_wire, false, None)
                    .is_none()
            );
        }
        let release = chat
            .observe(Some(&chunk), chat_wire, chat_wire, false, None)
            .unwrap();
        assert_eq!(release["buffered_chunks"], 20);
        assert_eq!(release["buffered_types"], json!([""]));
        assert_eq!(release["answer_started"], false);
    }

    #[test]
    fn start_buffer_trace_counts_a_coalesced_messages_chunk_once() {
        let wire = crate::wire::Wire::Messages;
        let chunk = vec![
            json!({"type": "message_start", "message": {"id": "msg-1"}}),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "answer"},
            }),
            json!({"type": "message_stop"}),
        ];
        let mut trace = StartBufferTrace::default();
        assert_eq!(
            trace
                .observe_chunk(&chunk, wire, wire, false, None)
                .unwrap(),
            json!({
                "released_by": "message_stop",
                "buffered_chunks": 1,
                "buffered_types": ["message_stop"],
                "answer_started": true,
                "thinking_seen": false,
            })
        );

        let mut trace = StartBufferTrace::default();
        let held = vec![
            json!({"type": "message_start"}),
            json!({"type": "content_block_start", "content_block": {"type": "text", "text": ""}}),
        ];
        for _ in 0..19 {
            assert!(
                trace
                    .observe_chunk(&held, wire, wire, false, None)
                    .is_none()
            );
        }
        let release = trace.observe_chunk(&held, wire, wire, false, None).unwrap();
        assert_eq!(release["buffered_chunks"], 20);
        assert_eq!(release["answer_started"], false);
    }
}
