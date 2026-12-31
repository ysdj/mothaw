//! The Messages-wire "thinking must be passed back" repair.
//!
//! The gateway keeps the learned requirement on the route state; this module
//! owns the wire-shape helpers and the original diagnostic summaries used by
//! its route trace and optional capture hook.

use serde_json::{Map, Value, json};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const REQUIREMENT_TTL_SECONDS: f64 = 12.0 * 60.0 * 60.0;
pub(super) const DECLINED_TTL_SECONDS: f64 = 10.0 * 60.0;
#[allow(dead_code)]
pub(super) const RETRY_METADATA_KEY: &str = "young_router_thinking_block_replay";
pub(super) const CAPTURE_PATH_ENV: &str = "YOUNG_ROUTER_CAPTURE_ANTHROPIC_BODY";

static CAPTURE_WRITTEN: AtomicBool = AtomicBool::new(false);

pub(super) fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn block_is_tool_call(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("tool_use" | "tool_call" | "function_call")
    )
}

/// Return a repaired copy of a Messages-shaped body, or None when no tool
/// turn is missing its preceding thinking block.
pub(super) fn with_inserted_thinking_blocks(body: &Value) -> Option<Value> {
    let mut repaired = body.clone();
    crate::thinking::insert(&mut repaired).then_some(repaired)
}

pub(super) fn is_thinking_required_error(status: u16, body: &[u8]) -> bool {
    crate::thinking::required_error(status, body)
}

pub(super) fn requirement_cache_key(session: &str, route_id: &str) -> String {
    format!(
        "session:{}:route:{route_id}",
        if session.is_empty() { "-" } else { session }
    )
}

/// The concise body account included in thinking_block_replay_start/error
/// traces.  Only counts are recorded; message text never enters this payload.
pub(super) fn body_thinking_summary(body: &Value) -> Value {
    let mut assistant_messages = 0u64;
    let mut tool_turns = 0u64;
    let mut tool_turns_without_thinking = 0u64;
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for message in messages {
            let Some(message) = message.as_object() else {
                continue;
            };
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            if !role.eq_ignore_ascii_case("assistant") {
                continue;
            }
            assistant_messages += 1;
            let Some(content) = message.get("content").and_then(Value::as_array) else {
                continue;
            };
            let has_tool = content.iter().any(block_is_tool_call);
            if !has_tool {
                continue;
            }
            tool_turns += 1;
            let has_thinking = content
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("thinking"));
            if !has_thinking {
                tool_turns_without_thinking += 1;
            }
        }
    }
    json!({
        "assistant_messages": assistant_messages,
        "tool_turns": tool_turns,
        "tool_turns_without_thinking": tool_turns_without_thinking
    })
}

fn sorted_keys(object: &Map<String, Value>) -> Vec<Value> {
    let mut keys: Vec<String> = object.keys().cloned().collect();
    keys.sort();
    keys.into_iter().map(Value::String).collect()
}

fn python_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// The shape-only diagnostic included on a repeated refusal (never message
/// contents).  Mirrors the original _body_shape_summary.
pub(super) fn body_shape_summary(body: &Value) -> Value {
    let sample_limit = 4usize;
    let mut shapes: Vec<(String, u64)> = Vec::new();
    let mut positions: Vec<(String, u64)> = Vec::new();
    let mut samples: Vec<Value> = Vec::new();
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for (index, message) in messages.iter().enumerate() {
            let Some(object) = message.as_object() else {
                continue;
            };
            let role = object.get("role").and_then(Value::as_str).unwrap_or("");
            let content = object.get("content").unwrap_or(&Value::Null);
            let key = match content {
                Value::String(_) => format!("{role}:str"),
                Value::Array(blocks) => {
                    let kinds: Vec<String> = blocks
                        .iter()
                        .map(|block| {
                            block
                                .get("type")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(|| "?".to_owned())
                        })
                        .collect();
                    format!(
                        "{role}:{}",
                        if kinds.is_empty() {
                            "empty".to_owned()
                        } else {
                            kinds.join("+")
                        }
                    )
                }
                other => format!("{role}:{}", python_type_name(other)),
            };
            if let Some(pair) = shapes.iter_mut().find(|(name, _)| name == &key) {
                pair.1 += 1;
            } else {
                shapes.push((key.clone(), 1));
            }
            if role == "assistant" && key.starts_with("assistant:") && key.contains("tool_use") {
                positions.push((index.to_string(), 1));
            }
            if role != "assistant" && content.is_string() {
                if samples.len() < sample_limit {
                    samples.push(json!({
                        "index": index,
                        "role": role,
                        "keys": sorted_keys(object)
                    }));
                }
            } else if role == "assistant"
                && content.is_array()
                && !key.contains("thinking")
                && samples.len() < sample_limit
            {
                let blocks = content.as_array().unwrap();
                let block_keys: Vec<Value> = blocks
                    .iter()
                    .take(3)
                    .map(|block| {
                        block
                            .as_object()
                            .map(sorted_keys)
                            .map(Value::Array)
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                samples.push(json!({
                    "index": index,
                    "role": role,
                    "keys": sorted_keys(object),
                    "block_keys": block_keys
                }));
            }
        }
    }
    shapes.sort_by(|a, b| b.1.cmp(&a.1));
    shapes.truncate(8);
    let mut shape_map = Map::new();
    for (key, count) in shapes {
        shape_map.insert(key, json!(count));
    }
    let mut position_map = Map::new();
    for (key, count) in positions.into_iter().rev().take(3).rev() {
        position_map.insert(key, json!(count));
    }
    json!({
        "shapes": Value::Object(shape_map),
        "positions": Value::Object(position_map),
        "samples": samples
    })
}

/// Optional offline capture requested with YOUNG_ROUTER_CAPTURE_ANTHROPIC_BODY.
/// Only the same allow-listed fields as the original are written, once.
pub(super) fn capture_body(body: &Value, refusal: &str) {
    if crate::activity::PRIVATE_CHAT.try_with(|_| ()).is_ok() {
        return;
    }
    let Ok(path) = std::env::var(CAPTURE_PATH_ENV) else {
        return;
    };
    let path = path.trim();
    if path.is_empty() || CAPTURE_WRITTEN.load(Ordering::Relaxed) {
        return;
    }
    let allowed = [
        "model",
        "messages",
        "system",
        "max_tokens",
        "thinking",
        "tools",
        "tool_choice",
        "temperature",
        "top_p",
        "stream",
    ];
    let mut body_map = Map::new();
    for key in allowed {
        if let Some(value) = body.get(key) {
            body_map.insert(key.to_owned(), value.clone());
        }
    }
    let cutoff = refusal.chars().take(2000).collect::<String>();
    let payload = json!({
        "captured_at": now(),
        "refusal": cutoff,
        "body": Value::Object(body_map)
    });
    if let Ok(serialized) = serde_json::to_string(&payload)
        && std::fs::write(path, serialized).is_ok()
    {
        CAPTURE_WRITTEN.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixed_history() -> Value {
        json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"list files"}]},
            {"role":"assistant","content":[{"type":"thinking","thinking":"hmm","signature":""},{"type":"tool_use","id":"t1","name":"shell","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"a.txt"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"shell","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"b.txt"}]},
            {"role":"assistant","content":[{"type":"text","text":"done"}]}
        ]})
    }

    #[test]
    fn inserts_the_placeholder_only_on_the_missing_tool_turn() {
        let body = mixed_history();
        let repaired = with_inserted_thinking_blocks(&body).unwrap();
        assert_eq!(repaired["messages"][3]["content"][0]["type"], "thinking");
        assert_eq!(repaired["messages"][3]["content"][0]["thinking"], "");
        assert_eq!(repaired["messages"][3]["content"][0]["signature"], "");
        assert_eq!(body["messages"][3]["content"].as_array().unwrap().len(), 1);
        assert_eq!(repaired["messages"][1], body["messages"][1]);
        assert_eq!(repaired["messages"][5], body["messages"][5]);
        assert!(with_inserted_thinking_blocks(&repaired).is_none());
    }

    #[test]
    fn summary_counts_tool_turns_and_missing_thinking() {
        assert_eq!(
            body_thinking_summary(&mixed_history()),
            json!({"assistant_messages":3,"tool_turns":2,"tool_turns_without_thinking":1})
        );
    }

    #[test]
    fn shape_summary_reports_shapes_without_text() {
        let summary = body_shape_summary(&mixed_history());
        assert_eq!(summary["shapes"]["assistant:thinking+tool_use"], 1);
        assert_eq!(summary["shapes"]["assistant:tool_use"], 1);
        assert_eq!(summary["positions"]["3"], 1);
        assert!(!summary.to_string().contains("list files"));
    }

    #[test]
    fn refusal_classifier_matches_only_the_endpoint_sentence() {
        assert!(is_thinking_required_error(
            400,
            b"the content[].thinking in the thinking mode must be passed back to the API"
        ));
        assert!(!is_thinking_required_error(400, b"context length exceeded"));
        assert!(!is_thinking_required_error(
            500,
            b"thinking must be passed back"
        ));
    }
}
