use crate::Shared;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const REASONING_TEXT_PLACEHOLDER: &str = "[reasoning text unavailable]";
pub(super) const REQUIREMENT_TTL_SECONDS: f64 = 6.0 * 3600.0;

/// Request-local operations, never a translated deployment request. Apply on the
/// source history and again on the target: conversion can discard reasoning
/// items, while encrypted/agent items must be repaired before that conversion.
#[derive(Default)]
pub(super) struct HistoryRepairs {
    pub strip_encrypted: bool,
    pub bridge_agent_items: bool,
    pub reasoning_text: Option<bool>,
    pub blank_signatures: bool,
}

impl HistoryRepairs {
    pub(super) fn apply(&self, body: &mut Value) {
        if self.strip_encrypted
            && let Some(repaired) = with_encrypted_replay_stripped(body)
        {
            *body = repaired.body;
        }
        if self.bridge_agent_items
            && let Some(repaired) = with_agent_message_items_as_user_messages(body)
        {
            *body = repaired.body;
        }
        if let Some(include_text_turns) = self.reasoning_text
            && let Some(repaired) = with_reasoning_text_replay(body, include_text_turns)
        {
            *body = repaired;
        }
        if self.blank_signatures
            && let Some(repaired) =
                super::thinking_signature_replay::with_blanked_thinking_signatures(body)
        {
            *body = repaired;
        }
    }
}

/// Only this deployment and wire may reuse the body or learn from its retry.
/// Keeping one entry per wire also bounds retries when a wire is revisited.
#[derive(Default)]
pub(super) struct RetryState {
    pub body: Option<Value>,
    pub reasoning_replay_retried: bool,
    pub reasoning_replay_error_logged: bool,
    pub thinking_signature_retried: bool,
    pub thinking_signature_error_logged: bool,
    pub function_tool_schema_compat_retried: bool,
    pub function_tool_schema_compat_retry_error_logged: bool,
    pub xhigh_reasoning_compat_retried: bool,
    pub xhigh_reasoning_compat_retry_error_logged: bool,
    pub xhigh_reasoning_compat_original_exception: Option<Value>,
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn readable_reasoning_text(item: &Value) -> Option<&str> {
    let content = item.get("content")?.as_array()?;
    for part in content {
        for field in ["reasoning_text", "text"] {
            if part
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                return part.get(field).and_then(Value::as_str);
            }
        }
    }
    None
}

fn blank_reasoning_text_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("reasoning_text")
        && !part
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
}

fn summary_text(item: &Value) -> Option<&str> {
    let summary = item.get("summary")?.as_array()?;
    for part in summary {
        for field in ["text", "summary_text"] {
            if part
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                return part.get(field).and_then(Value::as_str);
            }
        }
    }
    None
}

fn repaired_item(item: &Value) -> Option<Value> {
    if readable_reasoning_text(item).is_some() {
        return None;
    }
    let mut kept = item
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| !blank_reasoning_text_part(part))
        .cloned()
        .collect::<Vec<_>>();
    let text = summary_text(item)
        .unwrap_or(REASONING_TEXT_PLACEHOLDER)
        .to_owned();
    kept.push(json!({"type": "reasoning_text", "text": text}));
    let mut repaired = item.clone();
    repaired
        .as_object_mut()?
        .insert("content".into(), Value::Array(kept));
    Some(repaired)
}

fn repaired_message(message: &Value, include_text_turns: bool) -> Option<Value> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if !include_text_turns
        && !message
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
    {
        return None;
    }
    if message.get("reasoning_content").is_some() {
        return None;
    }
    let mut repaired = message.clone();
    repaired
        .as_object_mut()?
        .insert("reasoning_content".into(), Value::String(String::new()));
    Some(repaired)
}

fn synthesized_reasoning_item(seed: &str) -> Value {
    let seed = if seed.trim().is_empty() {
        "replay"
    } else {
        seed
    };
    json!({
        "type": "reasoning",
        "id": format!("yr_reasoning_{seed}"),
        "summary": [],
        "content": [{"type":"reasoning_text","text":REASONING_TEXT_PLACEHOLDER}],
    })
}

fn is_segment_boundary(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) == Some("function_call_output") {
        return true;
    }
    let kind = item.get("type").and_then(Value::as_str);
    let role = item.get("role").and_then(Value::as_str);
    matches!(kind, None | Some("message")) && matches!(role, Some("system" | "developer" | "user"))
}

fn flush_segment(
    repaired: &mut Vec<Value>,
    segment: &mut Vec<Value>,
    needs_text: &mut bool,
    has_text: &mut bool,
    segment_start: usize,
) {
    if *needs_text && !*has_text {
        let seed = segment
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
            .and_then(|item| item.get("call_id").or_else(|| item.get("id")))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("replay_{segment_start}"));
        repaired.push(synthesized_reasoning_item(&seed));
    }
    repaired.append(segment);
    *needs_text = false;
    *has_text = false;
}

fn resign_assistant_turns(items: &[Value], include_text_turns: bool) -> Option<Vec<Value>> {
    let mut repaired = Vec::with_capacity(items.len());
    let mut segment = Vec::new();
    let mut needs_text = false;
    let mut has_text = false;
    let mut segment_start = 0usize;
    for (index, item) in items.iter().enumerate() {
        if is_segment_boundary(item) {
            flush_segment(
                &mut repaired,
                &mut segment,
                &mut needs_text,
                &mut has_text,
                segment_start,
            );
            repaired.push(item.clone());
            segment_start = index + 1;
            continue;
        }
        let kind = item.get("type").and_then(Value::as_str);
        if kind == Some("function_call")
            || (include_text_turns
                && matches!(kind, None | Some("message"))
                && item.get("role").and_then(Value::as_str) == Some("assistant"))
        {
            needs_text = true;
        } else if kind == Some("reasoning") && readable_reasoning_text(item).is_some() {
            has_text = true;
        }
        segment.push(item.clone());
    }
    flush_segment(
        &mut repaired,
        &mut segment,
        &mut needs_text,
        &mut has_text,
        segment_start,
    );
    (repaired != items).then_some(repaired)
}

pub(super) fn with_reasoning_text_replay(body: &Value, include_text_turns: bool) -> Option<Value> {
    if let Some(items) = body.get("input").and_then(Value::as_array)
        && !items.is_empty()
    {
        let mut repaired = Vec::with_capacity(items.len());
        let mut changed = false;
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("reasoning")
                && let Some(fixed) = repaired_item(item)
            {
                repaired.push(fixed);
                changed = true;
                continue;
            }
            repaired.push(item.clone());
        }
        if let Some(filled) = resign_assistant_turns(&repaired, include_text_turns) {
            repaired = filled;
            changed = true;
        }
        if changed {
            let mut out = body.clone();
            out.as_object_mut()?
                .insert("input".into(), Value::Array(repaired));
            return Some(out);
        }
        return None;
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array)
        && !messages.is_empty()
    {
        let mut repaired = Vec::with_capacity(messages.len());
        let mut changed = false;
        for message in messages {
            if let Some(fixed) = repaired_message(message, include_text_turns) {
                repaired.push(fixed);
                changed = true;
                continue;
            }
            repaired.push(message.clone());
        }
        if changed {
            let mut out = body.clone();
            out.as_object_mut()?
                .insert("messages".into(), Value::Array(repaired));
            return Some(out);
        }
    }
    None
}

pub(super) fn is_contract_error(status: u16, bytes: &[u8]) -> bool {
    if status != 400 {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if !text.contains("thinking mode") && !text.contains("reasoning_text") {
        return false;
    }
    text.contains("must be passed back") || text.contains("reasoning_content")
}

#[derive(Debug)]
pub(super) struct EncryptedReplayStrip {
    pub body: Value,
    pub dropped_items: usize,
    pub dropped_by_type: BTreeMap<String, usize>,
    pub repaired_items: usize,
}

fn value_has_encrypted_content(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
                || fields.values().any(value_has_encrypted_content)
        }
        Value::Array(values) => values.iter().any(value_has_encrypted_content),
        _ => false,
    }
}

fn request_encrypted_replay_was_stripped(body: &Value) -> bool {
    body.get("encrypted_replay_stripped")
        .and_then(Value::as_bool)
        == Some(true)
        || ["litellm_metadata", "metadata"].iter().any(|key| {
            body.get(key)
                .and_then(|metadata| metadata.get("encrypted_replay_stripped"))
                .and_then(Value::as_bool)
                == Some(true)
        })
}

fn mark_encrypted_replay_stripped(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    object.insert("encrypted_replay_stripped".into(), Value::Bool(true));
    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert("encrypted_replay_stripped".into(), Value::Bool(true));
    object.insert("litellm_metadata".into(), Value::Object(metadata));
}

fn replay_item_without_encrypted_payload(item: &Value) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) == Some("reasoning") {
        return None;
    }
    let mut repaired = item.as_object()?.clone();
    repaired.remove("encrypted_content");
    if let Some(content) = repaired.get("content").and_then(Value::as_array) {
        let kept = content
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) != Some("encrypted_content"))
            .cloned()
            .collect::<Vec<_>>();
        if kept.len() != content.len() {
            if kept.is_empty() {
                repaired.remove("content");
            } else {
                repaired.insert("content".into(), Value::Array(kept));
            }
        }
    }
    let has_visible_field = repaired.iter().any(|(key, value)| {
        !matches!(key.as_str(), "type" | "id" | "status")
            && !value.is_null()
            && value.as_str() != Some("")
    });
    has_visible_field.then_some(Value::Object(repaired))
}

/// Remove signed history payloads after a route says it cannot decrypt them.
/// This follows the original per-item rule: a pure `reasoning` item is dropped,
/// while ordinary items keep every visible field and only lose the ciphertext.
pub(super) fn with_encrypted_replay_stripped(body: &Value) -> Option<EncryptedReplayStrip> {
    if request_encrypted_replay_was_stripped(body) {
        return None;
    }
    let items = body.get("input")?.as_array()?;
    if items.is_empty() {
        return None;
    }
    let mut kept = Vec::with_capacity(items.len());
    let mut dropped = BTreeMap::new();
    let mut repaired_items = 0usize;
    for item in items {
        if !value_has_encrypted_content(item) {
            kept.push(item.clone());
            continue;
        }
        if let Some(repaired) = replay_item_without_encrypted_payload(item) {
            repaired_items += 1;
            kept.push(repaired);
        } else {
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            *dropped.entry(kind).or_insert(0usize) += 1;
        }
    }
    if dropped.is_empty() && repaired_items == 0 {
        return None;
    }
    let dropped_items = dropped.values().sum();
    let mut out = body.clone();
    out.as_object_mut()?
        .insert("input".into(), Value::Array(kept));
    mark_encrypted_replay_stripped(&mut out);
    Some(EncryptedReplayStrip {
        body: out,
        dropped_items,
        dropped_by_type: dropped,
        repaired_items,
    })
}

pub(super) fn is_encrypted_replay_refused(status: u16, bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.is_empty() {
        return false;
    }
    let body_size = status == 413
        || (status == 400
            && [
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
            ]
            .iter()
            .any(|marker| text.contains(marker)));
    if body_size {
        return false;
    }
    text.contains("encrypted function output content could not be decrypted or decoded")
        || text.contains("encrypted content is tied to the organization that created it")
}

pub(super) fn is_agent_message_item_refused(status: u16, bytes: &[u8]) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    [
        "request field input must be a string",
        "`input` must be a string",
        "\"input\" must be a string",
        "'input' must be a string",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

pub(super) fn trace_exception(status: u16, bytes: &[u8]) -> Value {
    let raw = String::from_utf8_lossy(bytes);
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = normalized.chars().take(320).collect();
    let reason = super::trace_details::trace_reason(status, bytes);
    json!({
        "class": "BadRequestError",
        "status_code": status,
        "reason": reason,
        "text": text,
        "recovery_policy": super::trace_details::recovery_policy(status, bytes),
    })
}

fn local_gateway_auth_rejection_type(value: &Value) -> bool {
    let text = match value.as_str() {
        Some(text) => text,
        None => return false,
    };
    matches!(
        text.rsplit('.')
            .next()
            .unwrap_or(text)
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "no_db_connection"
            | "token_not_found_in_db"
            | "expired_key"
            | "auth_error"
            | "key_model_access_denied"
            | "team_model_access_denied"
            | "user_model_access_denied"
            | "org_model_access_denied"
            | "project_model_access_denied"
            | "agent_model_access_denied"
    )
}

pub(super) fn is_local_gateway_auth_rejection(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    local_gateway_auth_rejection_type(&value["type"])
        || local_gateway_auth_rejection_type(&value["error"]["type"])
        || local_gateway_auth_rejection_type(&value["error"]["original_exception"]["type"])
}

pub(super) fn upstream_thinking_replay_rejected_message(model_group: &str) -> String {
    format!(
        "The upstream refused this conversation's replayed thinking for {}: a thinking-mode route requires the reasoning text of earlier turns to be sent back, and this history no longer carries it. Start a new task; the same history meets the same refusal.",
        if model_group.trim().is_empty() {
            "the requested model"
        } else {
            model_group.trim()
        }
    )
}

pub(super) fn upstream_encrypted_replay_refused_message(model_group: &str) -> String {
    format!(
        "No candidate route could decrypt this conversation's encrypted history for {}: the signed items were produced by a different upstream organization. Start a new task so the history is minted again on one route.",
        if model_group.trim().is_empty() {
            "the requested model"
        } else {
            model_group.trim()
        }
    )
}

fn encrypted_part_is_plain_text(value: &str) -> bool {
    !value.trim().is_empty()
        && value
            .chars()
            .any(|character| character.is_whitespace() || !character.is_ascii())
}

fn agent_portable_content(item: &Value) -> (Vec<Value>, usize) {
    let mut parts = Vec::new();
    let mut dropped_encrypted = 0usize;
    match item.get("content") {
        Some(Value::String(text)) => {
            if !text.trim().is_empty() {
                parts.push(json!({"type":"input_text","text":text}));
            }
        }
        Some(Value::Array(content)) => {
            for part in content {
                let Some(block) = part.as_object() else {
                    continue;
                };
                match block.get("type").and_then(Value::as_str) {
                    Some("input_text" | "output_text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.trim().is_empty()
                        {
                            parts.push(json!({"type":"input_text","text":text}));
                        }
                    }
                    Some("input_image") => parts.push(Value::Object(block.clone())),
                    Some("encrypted_content") => {
                        let encrypted = block
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if encrypted_part_is_plain_text(encrypted) {
                            parts.push(json!({"type":"input_text","text":encrypted}));
                        } else {
                            dropped_encrypted += 1;
                        }
                    }
                    None if block.get("type").is_none_or(|value| value.is_null()) => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.trim().is_empty()
                        {
                            parts.push(json!({"type":"input_text","text":text}));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (parts, dropped_encrypted)
}

fn agent_message_is_descendant_final(item: &Value) -> bool {
    let author = item.get("author").and_then(Value::as_str).unwrap_or("");
    if item.get("type").and_then(Value::as_str) != Some("agent_message")
        || item.get("recipient").and_then(Value::as_str) != Some("/root")
        || !author.starts_with("/root/")
    {
        return false;
    }
    let (parts, _) = agent_portable_content(item);
    let text = parts
        .iter()
        .map(|part| part.get("text").and_then(Value::as_str).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    text.split('\n').next().unwrap_or("").trim() == "Message Type: FINAL_ANSWER"
}

pub(super) struct AgentMessageBridge {
    pub body: Value,
    pub stats: Value,
}

pub(super) fn with_agent_message_items_as_user_messages(
    body: &Value,
) -> Option<AgentMessageBridge> {
    let items = body.get("input")?.as_array()?;
    if items.is_empty() {
        return None;
    }
    let mut updated = Vec::with_capacity(items.len());
    let mut converted = 0usize;
    let mut dropped_empty = 0usize;
    let mut dropped_encrypted_parts = 0usize;
    let mut descendant_final_authors = serde_json::Map::new();
    let mut changed = false;
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("agent_message") {
            updated.push(item.clone());
            continue;
        }
        changed = true;
        let (parts, dropped) = agent_portable_content(item);
        dropped_encrypted_parts += dropped;
        if parts.is_empty() {
            dropped_empty += 1;
            continue;
        }
        converted += 1;
        let mut message = serde_json::Map::new();
        message.insert("type".into(), "message".into());
        message.insert("role".into(), "user".into());
        message.insert("content".into(), Value::Array(parts));
        if let Some(id) = item.get("id").and_then(Value::as_str)
            && !id.trim().is_empty()
        {
            message.insert("id".into(), id.into());
            if agent_message_is_descendant_final(item)
                && let Some(author) = item.get("author").and_then(Value::as_str)
            {
                descendant_final_authors.insert(id.to_owned(), author.into());
            }
        }
        updated.push(Value::Object(message));
    }
    if !changed {
        return None;
    }
    let mut stats = json!({
        "converted":converted,
        "dropped_empty":dropped_empty,
        "dropped_encrypted_parts":dropped_encrypted_parts
    });
    if !descendant_final_authors.is_empty() {
        stats.as_object_mut()?.insert(
            "descendant_final_authors".into(),
            Value::Object(descendant_final_authors),
        );
    }
    let mut out = body.clone();
    let object = out.as_object_mut()?;
    object.insert("input".into(), Value::Array(updated));
    // `_request_metadata_dict(...) or {}` in the original: a missing or
    // non-dict `litellm_metadata` starts from an empty dict instead of
    // aborting the bridge.
    let mut updated_metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    updated_metadata.insert("agent_message_items_bridged".into(), stats.clone());
    object.insert("litellm_metadata".into(), Value::Object(updated_metadata));
    Some(AgentMessageBridge { body: out, stats })
}

pub(super) fn state_path(app: &Shared) -> std::path::PathBuf {
    crate::runtime_store::state::deployment_cooldown_path()
        .unwrap_or_else(|| app.runtime.join("deployment-cooldowns.json"))
}

pub(super) fn requirement_key(route_id: &str, body: &Value) -> Option<String> {
    let wire = crate::runtime_store::state::reasoning_replay_wire(body)?;
    crate::runtime_store::state::reasoning_replay_cache_key(route_id, wire)
}

pub(super) fn required(app: &Shared, key: &str) -> bool {
    crate::runtime_store::state::reasoning_replay_required(&state_path(app), key, now())
        .unwrap_or(false)
}

pub(super) fn record_required(app: &Shared, key: &str) -> f64 {
    let now = now();
    let _ = crate::runtime_store::state::record_reasoning_replay_requirement(
        &state_path(app),
        key,
        now,
        REQUIREMENT_TTL_SECONDS,
    );
    now + REQUIREMENT_TTL_SECONDS
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unreadable_reasoning_uses_summary_or_placeholder_and_is_idempotent() {
        let blank = json!({
            "type":"reasoning","id":"r1","summary":[],
            "content":[{"type":"reasoning_text","text":" 	"}],"encrypted_content":"opaque"
        });
        let fixed = with_reasoning_text_replay(&json!({"input":[blank]}), false).unwrap();
        assert_eq!(
            fixed["input"][0]["content"],
            json!([{"type":"reasoning_text","text":REASONING_TEXT_PLACEHOLDER}])
        );
        assert_eq!(fixed["input"][0]["encrypted_content"], "opaque");
        assert!(with_reasoning_text_replay(&fixed, false).is_none());

        let summarized = json!({
            "type":"reasoning","id":"r2",
            "summary":[{"type":"summary_text","text":"actual thought"}]
        });
        let fixed = with_reasoning_text_replay(&json!({"input":[summarized]}), false).unwrap();
        assert_eq!(fixed["input"][0]["content"][0]["text"], "actual thought");
    }

    #[test]
    fn bare_assistant_segments_gain_one_reasoning_item_at_the_right_position() {
        let body = json!({"input":[
            {"type":"message","role":"user","content":"ls"},
            {"type":"message","role":"assistant","content":"checking"},
            {"type":"function_call","call_id":"call_9","name":"ls","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_9","output":"ok"}
        ]});
        let fixed = with_reasoning_text_replay(&body, false).unwrap();
        let items = fixed["input"].as_array().unwrap();
        assert_eq!(items[1]["type"], "reasoning");
        assert!(items[1]["id"].as_str().unwrap().contains("call_9"));
        assert_eq!(items[2]["type"], "message");
        assert!(with_reasoning_text_replay(&fixed, false).is_none());
    }

    #[test]
    fn chat_turns_need_reasoning_content_only_when_tool_calls_are_present() {
        let body = json!({"messages":[
            {"role":"user","content":"ls"},
            {"role":"assistant","content":"checking"},
            {"role":"assistant","content":"","tool_calls":[{"id":"call_1"}]}
        ]});
        let fixed = with_reasoning_text_replay(&body, false).unwrap();
        assert!(fixed["messages"][1].get("reasoning_content").is_none());
        assert_eq!(fixed["messages"][2]["reasoning_content"], "");
        assert!(with_reasoning_text_replay(&fixed, false).is_none());
    }

    #[test]
    fn contract_refusal_classifier_is_narrow() {
        assert!(is_contract_error(
            400,
            b"{\"error\":{\"message\":\"The reasoning_text in the thinking mode must be passed back to the API\"}}"
        ));
        assert!(is_contract_error(
            400,
            b"the reasoning_content in the thinking mode must be passed back"
        ));
        assert!(!is_contract_error(
            500,
            b"reasoning_text in the thinking mode must be passed back"
        ));
        assert!(!is_contract_error(400, b"messages must not be empty"));
    }

    fn mixed_encrypted_history() -> Value {
        json!({"model":"gpt","input":[
            {"role":"user","content":"keep working"},
            {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"reading"}],"encrypted_content":"opaque"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"I will read it."}]},
            {"type":"function_call","id":"fc_1","call_id":"call_1","name":"exec","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_1","output":"the file"},
            {"type":"agent_message","id":"msg_1","content":[{"type":"input_text","text":"subagent finished"},{"type":"encrypted_content","encrypted_content":"opaque"}]}
        ]})
    }

    #[test]
    fn encrypted_replay_strip_drops_only_the_signed_payload_and_marks_once() {
        let body = mixed_encrypted_history();
        let outcome = with_encrypted_replay_stripped(&body).unwrap();
        let items = outcome.body["input"].as_array().unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[4]["type"], "agent_message");
        assert_eq!(
            items[4]["content"],
            json!([{"type":"input_text","text":"subagent finished"}])
        );
        assert!(!outcome.body.to_string().contains("encrypted_content"));
        assert_eq!(outcome.dropped_items, 1);
        assert_eq!(outcome.dropped_by_type["reasoning"], 1);
        assert_eq!(outcome.repaired_items, 1);
        assert_eq!(outcome.body["encrypted_replay_stripped"], true);
        assert!(with_encrypted_replay_stripped(&outcome.body).is_none());
    }

    #[test]
    fn encrypted_replay_refusal_needs_its_wording_and_excludes_body_size() {
        assert!(is_encrypted_replay_refused(
            400,
            b"Encrypted function output content could not be decrypted or decoded."
        ));
        assert!(is_encrypted_replay_refused(
            502,
            b"{\"message\":\"encrypted content is tied to the organization that created it\"}"
        ));
        assert!(!is_encrypted_replay_refused(
            400,
            b"context length exceeded"
        ));
        assert!(!is_encrypted_replay_refused(
            413,
            b"Encrypted function output content could not be decrypted or decoded."
        ));
    }

    #[test]
    fn terminal_replay_messages_name_the_cause_and_model_group() {
        let thinking = upstream_thinking_replay_rejected_message("Demo");
        assert!(thinking.contains("replayed thinking"));
        assert!(thinking.contains("Demo"));
        let encrypted = upstream_encrypted_replay_refused_message("Demo");
        assert!(encrypted.contains("encrypted history"));
        assert!(encrypted.contains("Demo"));
    }

    #[test]
    fn unsupported_agent_messages_become_portable_user_messages() {
        let body = json!({"input":[
            {"type":"agent_message","id":"m1","author":"/root/child","recipient":"/root","content":[
                {"type":"output_text","text":"Message Type: FINAL_ANSWER"},
                {"type":"input_text","text":"done"},
                {"type":"input_image","image_url":"data:image/png;base64,AA"},
                {"type":"encrypted_content","encrypted_content":"ciphertext-only"}
            ]}
        ]});
        assert!(is_agent_message_item_refused(
            400,
            b"request field input must be a string"
        ));
        assert!(!is_agent_message_item_refused(
            500,
            b"request field input must be a string"
        ));
        let bridged = with_agent_message_items_as_user_messages(&body).unwrap();
        let message = &bridged.body["input"][0];
        assert_eq!(message["type"], "message");
        assert_eq!(message["role"], "user");
        assert_eq!(message["id"], "m1");
        assert_eq!(
            message["content"][0],
            json!({"type":"input_text","text":"Message Type: FINAL_ANSWER"})
        );
        assert_eq!(
            message["content"][1],
            json!({"type":"input_text","text":"done"})
        );
        assert_eq!(message["content"][2]["type"], "input_image");
        assert_eq!(bridged.stats["converted"], 1);
        assert_eq!(bridged.stats["dropped_encrypted_parts"], 1);
        assert_eq!(
            bridged.stats["descendant_final_authors"]["m1"],
            "/root/child"
        );
        assert!(with_agent_message_items_as_user_messages(&bridged.body).is_none());
    }

    #[test]
    fn agent_message_bridge_keeps_the_original_boundary_cases() {
        // A non-dict litellm_metadata is replaced with a fresh stats object
        // rather than aborting the conversion (`_request_metadata_dict(...) or {}`).
        let body = json!({
            "litellm_metadata": "not-a-dict",
            "input": [{"type":"agent_message","id":"m1","content":[{"type":"input_text","text":"task"}]}]
        });
        let bridged = with_agent_message_items_as_user_messages(&body).unwrap();
        assert_eq!(
            bridged.body["litellm_metadata"]["agent_message_items_bridged"]["converted"],
            1
        );
        assert_eq!(bridged.body["input"][0]["type"], "message");

        // An existing metadata dict keeps unrelated keys.
        let body = json!({
            "litellm_metadata": {"marker": "kept"},
            "input": [{"type":"agent_message","content":[{"type":"input_text","text":"task"}]}]
        });
        let bridged = with_agent_message_items_as_user_messages(&body).unwrap();
        assert_eq!(bridged.body["litellm_metadata"]["marker"], "kept");

        // A non-string type is not the null/missing-type branch: its text is
        // not smuggled in as a text part.
        let body = json!({"input":[{"type":"agent_message","content":[
            {"type": 5, "text": "smuggled"},
            {"type":"input_text","text":"real"}
        ]}]});
        let bridged = with_agent_message_items_as_user_messages(&body).unwrap();
        assert_eq!(
            bridged.body["input"][0]["content"],
            json!([{"type":"input_text","text":"real"}])
        );

        // The FINAL_ANSWER first-line test joins every portable part with a
        // newline; a leading image part contributes an empty first line.
        let body = json!({"input":[{
            "type":"agent_message","id":"m2","author":"/root/child","recipient":"/root",
            "content":[
                {"type":"input_image","image_url":"data:image/png;base64,AA"},
                {"type":"input_text","text":"Message Type: FINAL_ANSWER\nPayload:\ndone"}
            ]
        }]});
        let bridged = with_agent_message_items_as_user_messages(&body).unwrap();
        assert!(bridged.stats.get("descendant_final_authors").is_none());
    }

    #[test]
    fn local_gateway_auth_rejection_is_classified_by_litellm_error_type() {
        assert!(is_local_gateway_auth_rejection(
            br#"{"error":{"type":"no_db_connection","message":"No connected db."}}"#
        ));
        assert!(is_local_gateway_auth_rejection(
            br#"{"type":"litellm.proxy._types.ProxyErrorTypes.token_not_found_in_db"}"#
        ));
        assert!(!is_local_gateway_auth_rejection(
            br#"{"error":{"type":"invalid_request_error","message":"No connected db."}}"#
        ));
        let trace = trace_exception(
            400,
            br#"{"error":{"type":"no_db_connection","message":"No connected db."}}"#,
        );
        assert_eq!(trace["reason"], "local-gateway-auth-rejected");
    }
}
