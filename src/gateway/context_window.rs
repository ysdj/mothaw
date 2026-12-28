use crate::{Shared, config::Config};
use base64::Engine as _;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Mutex, OnceLock},
};
use tiktoken_rs::{cl100k_base_singleton, o200k_base_singleton};

const MIN_ELIDABLE_CHARS: usize = 400;
const MIN_TRUNCATABLE_CHARS: usize = 8000;
const TARGET_FRACTION: f64 = 0.9;
const EXCHANGE_BATCH_FRACTION: f64 = 0.02;
const TRUNCATE_HEAD_SHARE: f64 = 0.7;
const RETRY_FRACTIONS: [f64; 2] = [0.55, 0.3];
const NAMED_MAXIMUM_TARGET_FRACTIONS: [f64; 2] = [0.8, 0.5];
const TEXT_FIELDS: [&str; 4] = ["input_text", "output_text", "text", "summary_text"];
const IMAGE_BYTES_PER_TOKEN: f64 = 2.5;
const IMAGE_PIXELS_PER_TOKEN: u64 = 750;
const IMAGE_TILE_OVERHEAD_TOKENS: u64 = 85;
const BASE64_OVERHEAD: f64 = 4.0 / 3.0;
const DENSEST_BYTES_PER_TOKEN: f64 = 1.4;
const CODEX_USAGE_REQUEST_OVERHEAD_BYTES: u64 = 32_768;
const CODEX_USAGE_TOKENS_PER_BYTE: u64 = 1;
const SESSION_ID_KEY_FRAGMENTS: [&str; 4] =
    ["session_id", "thread_id", "conversation_id", "chat_id"];
const SESSION_NAME_KEY_FRAGMENTS: [&str; 8] = [
    "session_name",
    "session_title",
    "thread_name",
    "thread_title",
    "conversation_name",
    "conversation_title",
    "chat_name",
    "chat_title",
];

static ACCEPTED_SIZE: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

pub(super) fn request_id(body: &Value) -> Option<String> {
    for key in [
        "_young_router_request_log_id",
        "request_id",
        "litellm_call_id",
        "call_id",
    ] {
        if let Some(value) = body[key].as_str().map(str::trim).filter(|v| !v.is_empty()) {
            return Some(value.to_owned());
        }
    }
    for container in ["litellm_metadata", "metadata"] {
        for key in ["request_id", "litellm_call_id", "call_id"] {
            if let Some(value) = body[container][key]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn normalized_trace_key(key: &str) -> String {
    key.trim()
        .to_ascii_lowercase()
        .split(|character: char| !character.is_ascii_lowercase() && !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

fn trace_text(value: &str, limit: usize) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

pub(super) fn trace_session_value(body: &Value) -> Value {
    let mut result = serde_json::Map::new();
    fn capture(key: &str, value: &Value, result: &mut serde_json::Map<String, Value>, path: &str) {
        if !matches!(value, Value::String(_) | Value::Number(_)) {
            return;
        }
        let normal = normalized_trace_key(key);
        let id_match = SESSION_ID_KEY_FRAGMENTS
            .iter()
            .any(|fragment| normal.contains(fragment));
        let name_match = SESSION_NAME_KEY_FRAGMENTS
            .iter()
            .any(|fragment| normal.contains(fragment));
        if !id_match && !name_match {
            return;
        }
        let kind = if id_match { "id" } else { "name" };
        if result.contains_key(kind) {
            return;
        }
        let text = match value {
            Value::String(text) => trace_text(text, 180),
            Value::Number(value) => value.to_string(),
            _ => return,
        };
        if text.is_empty() {
            return;
        }
        result.insert(kind.to_owned(), Value::String(text));
        result.insert(format!("{kind}_key"), Value::String(key.to_owned()));
        result.insert(format!("{kind}_path"), Value::String(path.to_owned()));
    }
    fn visit(value: &Value, result: &mut serde_json::Map<String, Value>, path: &str, depth: usize) {
        if depth > 6 || (result.contains_key("id") && result.contains_key("name")) {
            return;
        }
        if let Value::Object(values) = value {
            for (key, nested) in values {
                let nested_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                capture(key, nested, result, &nested_path);
                if nested.is_object() || nested.is_array() {
                    visit(nested, result, &nested_path, depth + 1);
                }
            }
        } else if let Value::Array(items) = value {
            for (index, nested) in items.iter().take(20).enumerate() {
                let nested_path = format!("{path}[{index}]");
                if nested.is_object() || nested.is_array() {
                    visit(nested, result, &nested_path, depth + 1);
                }
            }
        }
    }
    visit(body, &mut result, "", 0);
    Value::Object(result)
}

fn has_image_input(value: &Value, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().any(|item| has_image_input(item, depth + 1)),
        Value::Object(values) => {
            let kind = values
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(kind, "input_image" | "image_url") {
                return true;
            }
            if matches!(
                values.get("image_url"),
                Some(Value::String(_)) | Some(Value::Object(_))
            ) {
                return true;
            }
            values
                .values()
                .any(|value| has_image_input(value, depth + 1))
        }
        _ => false,
    }
}

pub(super) fn input_token_upper_bound(
    headers: &axum::http::HeaderMap,
    body: &Value,
) -> Option<u64> {
    if !crate::gateway::generation::codex_client(headers, body) {
        return None;
    }
    if body.get("input").is_none() {
        return None;
    }
    if body
        .get("previous_response_id")
        .is_some_and(|value| match value {
            Value::String(value) => !value.trim().is_empty(),
            Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.),
            Value::Bool(value) => *value,
            Value::Array(items) => !items.is_empty(),
            Value::Object(values) => !values.is_empty(),
            Value::Null => false,
        })
    {
        return None;
    }
    if has_image_input(&body["input"], 0) || has_image_input(&body["messages"], 0) {
        return None;
    }
    const KEYS: [&str; 22] = [
        "model",
        "input",
        "instructions",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "reasoning",
        "text",
        "include",
        "temperature",
        "top_p",
        "max_output_tokens",
        "truncation",
        "response_format",
        "user",
        "service_tier",
        "seed",
        "stop",
        "store",
        "client_metadata",
        "prompt_cache_key",
        "metadata",
    ];
    let mut payload = serde_json::Map::new();
    for key in KEYS {
        let Some(value) = body.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        if !bound_jsonable(value, 0) {
            return None;
        }
        payload.insert(key.to_owned(), value.clone());
    }
    let bytes = serde_json::to_vec(&Value::Object(payload)).ok()?.len() as u64;
    Some((bytes + CODEX_USAGE_REQUEST_OVERHEAD_BYTES) * CODEX_USAGE_TOKENS_PER_BYTE)
}

fn bound_jsonable(value: &Value, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().all(|item| bound_jsonable(item, depth + 1)),
        Value::Object(values) => values
            .values()
            .all(|value| bound_jsonable(value, depth + 1)),
        Value::Number(value) => value.as_f64().is_some_and(|value| value.is_finite()),
        _ => true,
    }
}

fn accepted_size(model: &str) -> Option<u64> {
    ACCEPTED_SIZE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .get(model)
        .copied()
}

pub(super) fn record_accepted_size(model: &str, measured: u64) {
    if model.is_empty() || measured == 0 {
        return;
    }
    let mut sizes = ACCEPTED_SIZE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    sizes
        .entry(model.to_owned())
        .and_modify(|known| *known = (*known).min(measured))
        .or_insert(measured);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowChange {
    pub before: u64,
    pub after: u64,
    pub window: u64,
    pub truncated: bool,
    pub image_pass: bool,
}

fn payload_key(data: &Value) -> Option<&'static str> {
    for key in ["input", "messages"] {
        if data[key].as_array().is_some_and(|items| !items.is_empty()) {
            return Some(key);
        }
    }
    None
}

fn text_of(container: &Value) -> String {
    match container {
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            for field in TEXT_FIELDS {
                if let Some(text) = map.get(field).and_then(Value::as_str) {
                    return text.to_owned();
                }
            }
            String::new()
        }
        Value::Array(parts) => parts.iter().map(text_of).collect(),
        _ => String::new(),
    }
}

fn joined_text(value: &Value) -> String {
    let mut out = String::new();
    fn walk(value: &Value, out: &mut String) {
        match value {
            Value::String(text) => out.push_str(text),
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            Value::Object(map) => {
                if is_inline_image(value) {
                    return;
                }
                for value in map.values() {
                    walk(value, out);
                }
            }
            _ => {}
        }
    }
    // Credit an elision against the same text used for token estimation.
    // Counting opaque signatures here can evict an entire tool exchange.
    walk(&without_inline_image_bytes(value), &mut out);
    out
}

fn history_chars(items: &[Value]) -> usize {
    items
        .iter()
        .map(|item| joined_text(item).chars().count())
        .sum()
}

fn is_message_turn(item: &Value) -> bool {
    item["role"].is_string()
        && (item.get("type").is_none() || item["type"].is_null())
        && item.get("content").is_some()
}

fn messages_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Object(_) => joined_text(content),
        Value::Array(_) => joined_text(content),
        _ => String::new(),
    }
}

fn item_text(item: &Value) -> String {
    match item["type"].as_str() {
        Some("function_call_output" | "custom_tool_call_output") => text_of(&item["output"]),
        Some("message") => text_of(&item["content"]),
        Some("input_image") => item["image_url"].as_str().unwrap_or_default().to_owned(),
        _ if is_message_turn(item) => messages_text(&item["content"]),
        _ => String::new(),
    }
}

fn marker(item: &Value, chars: usize, kind: Option<&str>) -> String {
    let label = kind.unwrap_or(if item["type"] == "function_call_output" {
        "tool output"
    } else {
        "message"
    });
    format!("[{chars} characters of earlier {label} elided to fit this model's context window.]")
}

fn replace_text(container: &Value, text: &str) -> Option<Value> {
    match container {
        Value::String(_) => Some(Value::String(text.to_owned())),
        Value::Object(map) => {
            for field in TEXT_FIELDS {
                if map.get(field).is_some_and(Value::is_string) {
                    let mut updated = map.clone();
                    updated.insert(field.to_owned(), Value::String(text.to_owned()));
                    return Some(Value::Object(updated));
                }
            }
            None
        }
        Value::Array(parts) => {
            let mut replaced = false;
            let mut result = Vec::new();
            for part in parts {
                let is_text = part["type"]
                    .as_str()
                    .is_some_and(|kind| TEXT_FIELDS.contains(&kind));
                if is_text && !replaced {
                    let mut updated = part.clone();
                    updated["text"] = Value::String(text.to_owned());
                    result.push(updated);
                    replaced = true;
                } else if is_text {
                    continue;
                } else {
                    result.push(part.clone());
                }
            }
            replaced.then_some(Value::Array(result))
        }
        _ => None,
    }
}

fn carries_image(item: &Value) -> bool {
    for field in ["content", "output"] {
        if let Some(parts) = item[field].as_array() {
            if parts.iter().any(|part| {
                part["type"]
                    .as_str()
                    .is_some_and(|kind| kind.contains("image"))
            }) {
                return true;
            }
        }
    }
    false
}

fn elided_message_turn(item: &Value) -> Option<Value> {
    let content = item["content"].as_array()?;
    let mut rewritten = Vec::new();
    let mut changed = false;
    for block in content {
        let kind = block["type"].as_str().unwrap_or_default();
        let mut updated = block.clone();
        let handled = match kind {
            "tool_result" => {
                let chars = messages_text(&block["content"]).chars().count();
                if chars >= MIN_ELIDABLE_CHARS && !carries_image(block) {
                    updated["content"] = Value::String(marker(block, chars, Some("tool output")));
                    true
                } else {
                    false
                }
            }
            "tool_use" => {
                let chars = joined_text(&block["input"]).chars().count();
                if chars >= MIN_ELIDABLE_CHARS {
                    updated["input"] = json!({"elided": marker(block, chars, Some("tool input"))});
                    true
                } else {
                    false
                }
            }
            "thinking" => {
                let chars = block["thinking"]
                    .as_str()
                    .map_or(0, |text| text.chars().count());
                if chars >= MIN_ELIDABLE_CHARS {
                    updated["thinking"] = Value::String(marker(block, chars, Some("reasoning")));
                    updated["signature"] = Value::String(String::new());
                    true
                } else {
                    false
                }
            }
            "text" => {
                let chars = block["text"]
                    .as_str()
                    .map_or(0, |text| text.chars().count());
                if chars >= MIN_ELIDABLE_CHARS {
                    updated["text"] = Value::String(marker(block, chars, Some("message")));
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        rewritten.push(if handled { updated } else { block.clone() });
        changed |= handled;
    }
    if !changed {
        return None;
    }
    let mut updated = item.clone();
    updated["content"] = Value::Array(rewritten);
    Some(updated)
}

fn elide_item(item: &Value) -> Option<Value> {
    if is_message_turn(item) {
        return elided_message_turn(item);
    }
    if carries_image(item) {
        return None;
    }
    let chars = item_text(item).chars().count();
    if chars < MIN_ELIDABLE_CHARS {
        return None;
    }
    let marker = marker(item, chars, None);
    if matches!(
        item["type"].as_str(),
        Some("function_call_output" | "custom_tool_call_output")
    ) {
        let output =
            replace_text(&item["output"], &marker).unwrap_or_else(|| Value::String(marker.clone()));
        let mut updated = item.clone();
        updated["output"] = output;
        return Some(updated);
    }
    let content = replace_text(&item["content"], &marker)?;
    let mut updated = item.clone();
    updated["content"] = content;
    Some(updated)
}

fn messages_step_anchor(items: &[Value]) -> usize {
    for (index, item) in items.iter().enumerate().rev() {
        if !is_message_turn(item) || item["role"] != "assistant" {
            continue;
        }
        if item["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_use"))
        {
            return index;
        }
    }
    for (index, item) in items.iter().enumerate().rev() {
        if is_message_turn(item) && item["role"] == "user" {
            return index;
        }
    }
    items.len()
}

fn protected_index(items: &[Value]) -> usize {
    for (index, item) in items.iter().enumerate().rev() {
        if item["type"] == "message" && item["role"] == "user" {
            return index;
        }
    }
    for (index, item) in items.iter().enumerate().rev() {
        if item["type"] == "message" {
            return index;
        }
    }
    messages_step_anchor(items)
}

fn elidable(items: &[Value]) -> Vec<usize> {
    let protected = protected_index(items);
    let mut ranked: Vec<(usize, usize)> = items
        .iter()
        .enumerate()
        .take(protected)
        .filter_map(|(index, item)| {
            let chars = item_text(item).chars().count();
            (chars >= MIN_ELIDABLE_CHARS).then_some((chars, index))
        })
        .collect();
    ranked.sort_by(|a, b| b.cmp(a));
    ranked.into_iter().map(|(_, index)| index).collect()
}

fn is_marker_item(item: &Value) -> bool {
    if item["type"] != "message" {
        return false;
    }
    let text = item_text(item);
    text.starts_with('[') && text.contains("elided") && text.chars().count() < 400
}

fn droppable_tool_exchanges(items: &[Value], protected: usize) -> Vec<Vec<usize>> {
    let mut dropped = Vec::new();
    let mut index = 0;
    while index + 1 < protected {
        let turn = &items[index];
        let answer = &items[index + 1];
        if !is_message_turn(turn)
            || !is_message_turn(answer)
            || turn["role"] != "assistant"
            || answer["role"] != "user"
        {
            index += 1;
            continue;
        }
        let wanted: BTreeSet<&str> = turn["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_use")
            .filter_map(|block| block["id"].as_str())
            .collect();
        if wanted.is_empty() {
            index += 1;
            continue;
        }
        let answered: BTreeSet<&str> = answer["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .filter_map(|block| block["tool_use_id"].as_str())
            .collect();
        if wanted.iter().all(|id| answered.contains(id)) {
            dropped.push(vec![index, index + 1]);
            index += 2;
        } else {
            index += 1;
        }
    }
    dropped
}

fn droppable(items: &[Value]) -> Vec<Vec<usize>> {
    let protected = protected_index(items);
    let mut dropped = droppable_tool_exchanges(items, protected);
    let mut calls: BTreeMap<String, usize> = BTreeMap::new();
    let mut outputs: BTreeMap<String, usize> = BTreeMap::new();
    for (index, item) in items.iter().enumerate().take(protected) {
        let id = item["call_id"]
            .as_str()
            .or_else(|| item["id"].as_str())
            .filter(|id| !id.is_empty());
        let Some(id) = id else { continue };
        match item["type"].as_str() {
            Some("function_call") => {
                calls.insert(id.to_owned(), index);
            }
            Some("function_call_output") => {
                outputs.insert(id.to_owned(), index);
            }
            _ => {}
        }
    }
    for (id, call) in calls {
        if let Some(output) = outputs.get(&id) {
            dropped.push(vec![call.min(*output), call.max(*output)]);
        }
    }
    for (index, item) in items.iter().enumerate().take(protected) {
        if is_marker_item(item) {
            dropped.push(vec![index]);
        }
    }
    dropped.sort_unstable();
    dropped
}

fn finished_responses_tool_outputs(items: &[Value]) -> Vec<usize> {
    let protected = protected_index(items);
    let is_output = |item: &Value| {
        matches!(
            item["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output" | "tool_search_output")
        )
    };
    let latest = (protected + 1..items.len())
        .filter(|index| is_output(&items[*index]))
        .next_back();
    let Some(latest) = latest else {
        return Vec::new();
    };
    let mut calls = BTreeSet::new();
    let mut ranked = Vec::new();
    for (index, item) in items.iter().enumerate().take(latest).skip(protected + 1) {
        match item["type"].as_str() {
            Some("function_call" | "custom_tool_call") => {
                if let Some(id) = item["call_id"].as_str() {
                    calls.insert(id.to_owned());
                }
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                if item["call_id"]
                    .as_str()
                    .is_some_and(|id| calls.contains(id))
                {
                    let chars = item_text(item).chars().count();
                    if chars >= MIN_ELIDABLE_CHARS {
                        ranked.push((chars, index));
                    }
                }
            }
            _ => {}
        }
    }
    ranked.sort_by(|a, b| b.cmp(a));
    ranked.into_iter().map(|(_, index)| index).collect()
}

fn fitted_items(
    items: &[Value],
    count: u64,
    target: u64,
    include_finished_outputs: bool,
    messages_request: Option<&Value>,
) -> Option<Vec<Value>> {
    let total_chars = history_chars(items);
    if total_chars == 0 {
        return None;
    }
    let chars_per_token = (total_chars as f64 / count.max(1) as f64).max(0.25);
    let mut rewritten = items.to_vec();
    let mut remaining = count;
    let mut changed = false;
    let mut candidates = elidable(items);
    if include_finished_outputs {
        candidates.extend(finished_responses_tool_outputs(items));
    }
    for index in candidates {
        if remaining <= target {
            break;
        }
        let item = &rewritten[index];
        let Some(elided) = elide_item(item) else {
            continue;
        };
        let replaced_chars = joined_text(item).chars().count();
        remaining = remaining.saturating_sub((replaced_chars as f64 / chars_per_token) as u64);
        rewritten[index] = elided;
        changed = true;
    }
    // After elision, tool wrappers can dominate the prompt. Recount the
    // actual Messages wire including its system and tool declarations.
    if let Some(request) = messages_request.filter(|_| changed && remaining > target) {
        remaining = messages_tokens(request, Value::Array(rewritten.clone()));
    }
    if remaining > target {
        // Anchor batches at the oldest complete exchange. A growing replay
        // then keeps the same prefix until the next batch is needed.
        let batch =
            messages_request.map_or(0, |_| (target as f64 * EXCHANGE_BATCH_FRACTION) as u64);
        let mut used = 0;
        let mut removed = vec![false; rewritten.len()];
        for group in droppable(&rewritten) {
            let cost = group
                .iter()
                .map(|&index| {
                    let item = &rewritten[index];
                    if messages_request.is_some() {
                        estimate(item, None)
                    } else {
                        (item_text(item).chars().count() as f64 / chars_per_token) as u64
                    }
                })
                .sum::<u64>();
            if used + cost > batch {
                if remaining <= target {
                    break;
                }
                used = 0;
            }
            for index in group {
                removed[index] = true;
            }
            changed = true;
            used += cost;
            remaining = remaining.saturating_sub(cost);
            if remaining <= target && used >= batch {
                break;
            }
        }
        rewritten = rewritten
            .into_iter()
            .zip(removed)
            .filter_map(|(item, discard)| (!discard).then_some(item))
            .collect();
    }
    changed.then_some(rewritten)
}

fn shorten(data: &Value, count: u64, window: u64, target: u64) -> Option<Value> {
    let key = payload_key(data)?;
    let items = data[key].as_array()?;
    let rewritten = fitted_items(
        items,
        count,
        target.min(window),
        false,
        (key == "messages").then_some(data),
    )?;
    let mut updated = data.clone();
    updated[key] = Value::Array(rewritten);
    Some(updated)
}

fn prefix_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn suffix_chars(text: &str, count: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let start = chars.len().saturating_sub(count);
    chars[start..].iter().collect()
}

fn truncation_marker(removed: usize, kind: &str) -> String {
    format!(
        "[context truncated: {removed} characters of this {kind} were removed because the request exceeded the upstream input window; the beginning and the end of it are kept]"
    )
}

fn truncated_text(text: &str, keep: usize, kind: &str) -> Option<String> {
    let len = text.chars().count();
    if len <= keep.saturating_add(MIN_TRUNCATABLE_CHARS) {
        return None;
    }
    let head_chars = (keep as f64 * TRUNCATE_HEAD_SHARE).floor() as usize;
    let tail_chars = keep.saturating_sub(head_chars);
    let head = prefix_chars(text, head_chars);
    let tail = suffix_chars(text, tail_chars);
    let removed = len.saturating_sub(head_chars + tail_chars);
    Some(format!(
        "{head}\n\n{}\n\n{tail}",
        truncation_marker(removed, kind)
    ))
}

fn truncated_item(item: &Value, want_chars: usize) -> Option<(Value, usize)> {
    let content = item["content"].as_array()?;
    let mut rewritten = Vec::new();
    let mut remaining = want_chars;
    let mut freed = 0usize;
    let mut changed = false;
    for block in content {
        if remaining == 0 {
            rewritten.push(block.clone());
            continue;
        }
        let kind = block["type"].as_str().unwrap_or_default();
        if kind == "tool_result" && !carries_image(block) {
            let text = messages_text(&block["content"]);
            let len = text.chars().count();
            if len >= MIN_TRUNCATABLE_CHARS {
                let keep = len.saturating_sub(remaining).max(MIN_TRUNCATABLE_CHARS);
                if let Some(cut) = truncated_text(&text, keep, "tool output") {
                    let mut updated = block.clone();
                    updated["content"] = Value::String(cut.clone());
                    rewritten.push(updated);
                    let gained = len.saturating_sub(cut.chars().count());
                    freed += gained;
                    remaining = remaining.saturating_sub(gained);
                    changed = true;
                    continue;
                }
            }
        } else if kind == "text" {
            let text = block["text"].as_str().unwrap_or_default();
            let len = text.chars().count();
            if len >= MIN_TRUNCATABLE_CHARS {
                let keep = len.saturating_sub(remaining).max(MIN_TRUNCATABLE_CHARS);
                if let Some(cut) = truncated_text(text, keep, "message") {
                    let mut updated = block.clone();
                    updated["text"] = Value::String(cut.clone());
                    rewritten.push(updated);
                    let gained = len.saturating_sub(cut.chars().count());
                    freed += gained;
                    remaining = remaining.saturating_sub(gained);
                    changed = true;
                    continue;
                }
            }
        }
        rewritten.push(block.clone());
    }
    if !changed {
        return None;
    }
    let mut updated = item.clone();
    updated["content"] = Value::Array(rewritten);
    Some((updated, freed))
}

fn truncated_tail(items: &[Value], count: u64, limit: u64) -> Option<Vec<Value>> {
    let protected = protected_index(items);
    if protected >= items.len() || count <= limit {
        return None;
    }
    let total_chars = history_chars(items);
    if total_chars == 0 {
        return None;
    }
    let chars_per_token = (total_chars as f64 / count.max(1) as f64).max(0.25);
    let want_chars = (((count - limit) as f64 * chars_per_token / 0.7) as usize) + 2048;
    let mut order: Vec<usize> = (protected..items.len()).collect();
    order.sort_by_key(|index| std::cmp::Reverse(item_text(&items[*index]).chars().count()));
    let mut rewritten = items.to_vec();
    let mut freed = 0usize;
    for index in order {
        if freed >= want_chars {
            break;
        }
        let Some((updated, gained)) = truncated_item(&items[index], want_chars - freed) else {
            continue;
        };
        rewritten[index] = updated;
        freed += gained;
    }
    (freed > 0).then_some(rewritten)
}

fn python_json(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write(item, out);
                }
                out.push(']');
            }
            Value::Object(values) => {
                out.push('{');
                for (index, (key, item)) in values.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()));
                    out.push_str(": ");
                    write(item, out);
                }
                out.push('}');
            }
            _ => out.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "null".into())),
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

fn is_inline_image(value: &Value) -> bool {
    if !value["type"]
        .as_str()
        .is_some_and(|kind| kind.contains("image"))
    {
        return false;
    }
    if let Some(source) = value["source"].as_object() {
        return source
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|data| !data.is_empty())
            || source.get("url").is_some_and(Value::is_string);
    }
    let url = match &value["image_url"] {
        Value::Object(object) => object.get("url").and_then(Value::as_str),
        value => value.as_str(),
    };
    url.is_some_and(|url| !url.is_empty())
}

fn without_inline_image_bytes(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(without_inline_image_bytes).collect()),
        Value::Object(values) => {
            if is_inline_image(value) {
                let mut updated = values.clone();
                if let Some(source) = updated.get_mut("source").and_then(Value::as_object_mut)
                    && source.get("data").is_some_and(Value::is_string)
                {
                    source.insert("data".into(), Value::String(String::new()));
                    return Value::Object(updated);
                }
                if let Some(image_url) = updated.get_mut("image_url") {
                    match image_url {
                        Value::Object(value) => {
                            value.insert("url".into(), Value::String("data:image/;base64,".into()));
                        }
                        _ => *image_url = Value::String("data:image/;base64,".into()),
                    }
                    return Value::Object(updated);
                }
                return Value::Object(updated);
            }
            let thinking = value["type"] == "thinking";
            Value::Object(
                values
                    .iter()
                    .map(|(key, item)| {
                        let text = if thinking && key == "signature" && item.is_string() {
                            Value::String(String::new())
                        } else {
                            without_inline_image_bytes(item)
                        };
                        (key.clone(), text)
                    })
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}

fn nested_tool_result_images(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                nested_tool_result_images(item, found);
            }
        }
        Value::Object(values) => {
            if values.get("type").and_then(Value::as_str) == Some("tool_result") {
                if let Some(content) = values.get("content").and_then(Value::as_array) {
                    for part in content {
                        if let Some(data) = part
                            .get("source")
                            .and_then(|source| source.get("data"))
                            .and_then(Value::as_str)
                            .filter(|data| !data.is_empty())
                        {
                            found.push(data.to_owned());
                        }
                    }
                }
                return;
            }
            for item in values.values() {
                nested_tool_result_images(item, found);
            }
        }
        _ => {}
    }
}

fn source_image_bodies(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                source_image_bodies(item, found);
            }
        }
        Value::Object(values) => {
            if let Some(data) = values
                .get("source")
                .and_then(|source| source.get("data"))
                .and_then(Value::as_str)
                .filter(|data| !data.is_empty())
            {
                found.push(data.to_owned());
                return;
            }
            for item in values.values() {
                source_image_bodies(item, found);
            }
        }
        _ => {}
    }
}

fn inline_url_bodies(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                inline_url_bodies(item, found);
            }
        }
        Value::Object(values) => {
            if is_inline_image(value)
                && let Some(image_url) = values.get("image_url")
            {
                let url = match image_url {
                    Value::Object(value) => value.get("url"),
                    value => Some(value),
                }
                .and_then(Value::as_str);
                if let Some(body) = url
                    .and_then(|url| url.split_once(";base64,").map(|(_, body)| body))
                    .filter(|body| !body.is_empty())
                {
                    found.push(body.to_owned());
                    return;
                }
            }
            for item in values.values() {
                inline_url_bodies(item, found);
            }
        }
        _ => {}
    }
}

fn base64_head(body: &str) -> Vec<u8> {
    let mut head = body
        .as_bytes()
        .iter()
        .copied()
        .take(96 * 1024)
        .collect::<Vec<_>>();
    while head.len() % 4 != 0 {
        head.pop();
    }
    base64::engine::general_purpose::STANDARD
        .decode(head)
        .unwrap_or_default()
}

fn image_token_estimate(items: &Value) -> u64 {
    let mut nested = Vec::new();
    nested_tool_result_images(items, &mut nested);
    let nested_set: BTreeSet<&str> = nested.iter().map(String::as_str).collect();
    let mut total = nested.iter().map(|body| body.len() as u64).sum::<u64>();

    let mut sources = Vec::new();
    source_image_bodies(items, &mut sources);
    inline_url_bodies(items, &mut sources);
    for body in sources {
        if nested_set.contains(body.as_str()) {
            continue;
        }
        let head = base64_head(&body);
        let (width, height) = crate::image_context::image_dimensions(&head);
        if let (Some(width), Some(height)) = (width, height)
            && width > 0
            && height > 0
        {
            let pixels = u64::from(width) * u64::from(height);
            total += pixels.div_ceil(IMAGE_PIXELS_PER_TOKEN) + IMAGE_TILE_OVERHEAD_TOKENS;
        } else {
            let raw_len = body.len() as f64 * 3.0 / 4.0;
            total += ((raw_len * BASE64_OVERHEAD / IMAGE_BYTES_PER_TOKEN).floor()) as u64;
        }
    }
    total
}

fn estimate(value: &Value, tools: Option<&Value>) -> u64 {
    let stripped = without_inline_image_bytes(value);
    let text = python_json(&stripped);
    let mut tokens = o200k_base_singleton().count_ordinary(&text) as u64;
    if let Some(tools) = tools.filter(|value| !value.is_null()) {
        let stripped_tools = without_inline_image_bytes(tools);
        tokens += o200k_base_singleton().count_ordinary(&python_json(&stripped_tools)) as u64;
    }
    tokens.max(1)
}

#[derive(Clone, Debug)]
enum ResponsesContent {
    None,
    Text(String),
    Blocks(Vec<ResponsesBlock>),
}

#[derive(Clone, Debug)]
enum ResponsesBlock {
    Text(String),
    Image {
        url: String,
        detail: String,
    },
    Audio {
        data: String,
    },
    File {
        file_data: Option<String>,
        filename: Option<String>,
    },
}

#[derive(Clone, Debug)]
struct ResponsesMessage {
    role: String,
    content: ResponsesContent,
    tool_calls: Vec<String>,
    tool_call_id: Option<String>,
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => python_json(value),
    }
}

fn response_role(item: &Value) -> String {
    item.get("role")
        .filter(|value| python_truthy(value))
        .map(python_str)
        .unwrap_or_else(|| "user".into())
}

fn response_image_block(item: &Value) -> Result<Option<ResponsesBlock>, ()> {
    let Some(object) = item.as_object() else {
        return Ok(None);
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Ok(None);
    };
    if !matches!(kind, "input_image" | "image_url" | "computer_screenshot") {
        return Ok(None);
    }
    let declared = object.contains_key("image_url") || object.contains_key("url");
    if !declared {
        // LiteLLM validates every `input_image` part through its image builder;
        // the other spellings are only decoded when a source field exists.
        return if kind == "input_image" {
            Err(())
        } else {
            Ok(None)
        };
    }
    let Some(source) = object
        .get("image_url")
        .filter(|value| python_truthy(value))
        .or_else(|| object.get("url"))
    else {
        return Err(());
    };
    let fields = source.as_object();
    if fields.is_some_and(|fields| {
        ["format", "mime_type", "content_type"]
            .iter()
            .filter_map(|key| fields.get(*key))
            .any(|value| python_truthy(value) && !value.is_string())
    }) {
        return Err(());
    }
    let Some(url) = fields
        .and_then(|fields| fields.get("url"))
        .or_else(|| (!source.is_object()).then_some(source))
        .and_then(Value::as_str)
    else {
        return Err(());
    };
    if url.is_empty() {
        return Err(());
    }
    let nested_detail = fields
        .and_then(|fields| fields.get("detail"))
        .filter(|detail| python_truthy(detail));
    let detail = nested_detail
        .or_else(|| object.get("detail").filter(|detail| python_truthy(detail)))
        .and_then(Value::as_str)
        .unwrap_or("auto");
    Ok(Some(ResponsesBlock::Image {
        url: url.to_owned(),
        detail: detail.to_owned(),
    }))
}

fn response_audio_block(item: &Value) -> Result<Option<ResponsesBlock>, ()> {
    let Some(object) = item.as_object() else {
        return Ok(None);
    };
    if object.get("type").and_then(Value::as_str) != Some("input_audio") {
        return Ok(None);
    }
    let Some(audio) = object.get("input_audio").and_then(Value::as_object) else {
        return Err(());
    };
    let Some(data) = audio.get("data").and_then(Value::as_str) else {
        return Err(());
    };
    if audio.get("format").and_then(Value::as_str).is_none() {
        return Err(());
    }
    Ok(Some(ResponsesBlock::Audio {
        data: data.to_owned(),
    }))
}

fn response_file_block(item: &Value, declared_only: bool) -> Result<Option<ResponsesBlock>, ()> {
    let Some(object) = item.as_object() else {
        return Ok(None);
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Ok(None);
    };
    if !matches!(kind, "input_file" | "file") {
        return Ok(None);
    }
    if object.contains_key("file") && !object["file"].is_object() {
        return Err(());
    }
    let nested = object.get("file").and_then(Value::as_object);
    if declared_only || kind == "file" {
        let declared = ["file_data", "file_id", "file_url"].iter().any(|key| {
            object.contains_key(*key) || nested.is_some_and(|nested| nested.contains_key(*key))
        });
        if !declared && !(object.contains_key("file") && nested.is_none()) {
            return Ok(None);
        }
    }
    let field = |key: &str| match object.get(key) {
        Some(value) if !value.is_null() => Some(value),
        _ => nested.and_then(|nested| nested.get(key)),
    };
    let string = |key: &str| -> Option<String> {
        field(key)
            .filter(|value| python_truthy(value))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    for key in ["file_data", "filename", "detail", "file_id", "file_url"] {
        if field(key).is_some_and(|value| python_truthy(value) && !value.is_string()) {
            return Err(());
        }
    }
    for key in ["format", "mime_type", "content_type"] {
        if field(key).is_some_and(|value| python_truthy(value) && !value.is_string()) {
            return Err(());
        }
    }
    Ok(Some(ResponsesBlock::File {
        file_data: string("file_data"),
        filename: string("filename"),
    }))
}

fn decode_responses_media_block(item: &Value) -> Result<Option<ResponsesBlock>, ()> {
    if let Some(image) = response_image_block(item)? {
        return Ok(Some(image));
    }
    if let Some(audio) = response_audio_block(item)? {
        return Ok(Some(audio));
    }
    response_file_block(item, true)
}

fn transform_response_content(content: &Value) -> Result<Option<ResponsesContent>, ()> {
    match content {
        Value::Null => Ok(Some(ResponsesContent::Text(String::new()))),
        Value::String(text) => Ok(Some(ResponsesContent::Text(text.clone()))),
        Value::Array(parts) => {
            let mut blocks = Vec::new();
            for part in parts {
                match part {
                    Value::String(text) => blocks.push(ResponsesBlock::Text(text.clone())),
                    Value::Object(values) => {
                        if let Some(image) = response_image_block(part)? {
                            blocks.push(image);
                            continue;
                        }
                        if let Some(media) = response_audio_block(part)? {
                            blocks.push(media);
                            continue;
                        }
                        if let Some(media) = response_file_block(part, false)? {
                            blocks.push(media);
                            continue;
                        }
                        match values.get("type").and_then(Value::as_str) {
                            Some("refusal") => {
                                if let Some(refusal) = values.get("refusal").and_then(Value::as_str)
                                {
                                    blocks.push(ResponsesBlock::Text(refusal.to_owned()));
                                }
                            }
                            Some("encrypted_content") => {
                                if let Some(value) =
                                    values.get("encrypted_content").filter(|v| !v.is_null())
                                {
                                    blocks.push(ResponsesBlock::Text(python_str(value)));
                                }
                            }
                            _ => {
                                if let Some(value) =
                                    values.get("text").filter(|value| !value.is_null())
                                {
                                    blocks.push(ResponsesBlock::Text(if python_truthy(value) {
                                        python_str(value)
                                    } else {
                                        String::new()
                                    }));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Some(ResponsesContent::Blocks(blocks)))
        }
        _ => Ok(None),
    }
}

fn tool_output_content(output: Option<&Value>) -> Result<ResponsesContent, ()> {
    let Some(output) = output.filter(|value| !value.is_null()) else {
        return Ok(ResponsesContent::Text(String::new()));
    };
    Ok(match output {
        Value::String(text) => ResponsesContent::Text(text.clone()),
        Value::Object(_) => match decode_responses_media_block(output)? {
            Some(media) => ResponsesContent::Blocks(vec![media]),
            None => ResponsesContent::Text(python_json(output)),
        },
        Value::Array(parts) => {
            let mut blocks = Vec::new();
            let mut text_parts = Vec::new();
            for part in parts {
                let Some(values) = part.as_object() else {
                    continue;
                };
                if matches!(
                    values.get("type").and_then(Value::as_str),
                    Some("input_text" | "output_text" | "text")
                ) {
                    if let Some(text) = values.get("text").and_then(Value::as_str) {
                        text_parts.push(text.to_owned());
                        if !text.is_empty() {
                            blocks.push(ResponsesBlock::Text(text.to_owned()));
                        }
                    }
                } else if let Some(media) = decode_responses_media_block(part)? {
                    blocks.push(media);
                }
            }
            if blocks
                .iter()
                .any(|block| !matches!(block, ResponsesBlock::Text(_)))
            {
                ResponsesContent::Blocks(blocks)
            } else if text_parts.iter().any(|text| !text.is_empty())
                || text_parts.len() == parts.len()
            {
                ResponsesContent::Text(text_parts.concat())
            } else {
                ResponsesContent::Text(python_json(output))
            }
        }
        _ => ResponsesContent::Text(python_json(output)),
    })
}

fn reasoning_text_from_content(item: &Value) -> Option<String> {
    let content = item.get("content")?;
    if let Some(text) = content.as_str()
        && !text.trim().is_empty()
    {
        return Some(text.to_owned());
    }
    let parts = content.as_array()?;
    let text = parts
        .iter()
        .filter_map(|part| {
            let values = part.as_object()?;
            if matches!(
                values.get("type").and_then(Value::as_str),
                Some("encrypted_content" | "redacted_thinking")
            ) {
                return None;
            }
            let text = values.get("text")?.as_str()?.trim();
            (!text.is_empty()).then_some(text)
        })
        .collect::<Vec<_>>();
    (!text.is_empty()).then(|| text.join("\n"))
}

fn reasoning_text_from_summary(item: &Value) -> Option<String> {
    let summary = item.get("summary")?.as_array()?;
    let text = summary
        .iter()
        .filter_map(|part| {
            let text = part.as_object()?.get("text")?.as_str()?.trim();
            (!text.is_empty()).then_some(text)
        })
        .collect::<Vec<_>>();
    (!text.is_empty()).then(|| text.join("\n"))
}

fn compaction_summary(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("compaction") {
        return None;
    }
    let encrypted = item.get("encrypted_content").and_then(Value::as_str)?;
    let original = encrypted
        .strip_prefix("litellm_enc:")
        .and_then(|wrapped| wrapped.split_once(';').map(|(_, original)| original))
        .unwrap_or(encrypted);
    let decoded: Value = serde_json::from_str(original).ok()?;
    let object = decoded.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("compaction") {
        return None;
    }
    object
        .get("content")
        .and_then(Value::as_str)
        .filter(|content| !content.is_empty())
        .map(str::to_owned)
}

fn is_instruction_item(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    if object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message")
        != "message"
    {
        return false;
    }
    matches!(
        object.get("role").and_then(Value::as_str),
        Some("system" | "developer")
    )
}

fn is_turn_item(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    if kind == "message" {
        return object.get("role").and_then(Value::as_str) == Some("assistant");
    }
    kind == "reasoning"
        || (object.get("call_id").and_then(Value::as_str).is_some() && !kind.ends_with("_output"))
}

fn responses_read_items(items: &[Value]) -> Vec<&Value> {
    let newest = (1..items.len())
        .rev()
        .find(|index| compaction_summary(&items[*index]).is_some())
        .unwrap_or(0);
    if newest == 0 {
        return items.iter().collect();
    }
    let earlier = &items[..newest];
    let later = &items[newest..];
    let answered: BTreeSet<&str> = later
        .iter()
        .filter_map(|item| item.get("call_id").and_then(Value::as_str))
        .collect();
    let mut last_by_call_id = BTreeMap::new();
    for (index, item) in earlier.iter().enumerate() {
        if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
            last_by_call_id.insert(call_id, index);
        }
    }
    let answered_later: BTreeSet<usize> = last_by_call_id
        .into_iter()
        .filter_map(|(call_id, index)| answered.contains(call_id).then_some(index))
        .collect();
    let mut moved = BTreeSet::new();
    let mut index = 0;
    while index < earlier.len() {
        if !is_turn_item(&earlier[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < earlier.len() && is_turn_item(&earlier[index]) {
            index += 1;
        }
        if (start..index).any(|position| answered_later.contains(&position)) {
            for position in start..index {
                if earlier[position]
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_none()
                    || answered_later.contains(&position)
                {
                    moved.insert(position);
                }
            }
        }
    }
    let moved_call_ids: BTreeSet<&str> = moved
        .iter()
        .filter_map(|index| earlier[*index].get("call_id").and_then(Value::as_str))
        .collect();
    let first_answer = later
        .iter()
        .position(|item| {
            item.get("call_id")
                .and_then(Value::as_str)
                .is_some_and(|call_id| moved_call_ids.contains(call_id))
        })
        .unwrap_or(later.len());
    let mut result = Vec::with_capacity(items.len());
    for (position, item) in earlier.iter().enumerate() {
        if !moved.contains(&position) && is_instruction_item(item) {
            result.push(item);
        }
    }
    result.extend(later[..first_answer].iter());
    result.extend(moved.iter().map(|index| &earlier[*index]));
    result.extend(later[first_answer..].iter());
    result
}

fn response_tool_call_arguments(item: &Value) -> String {
    const REDACTED: &str = "[REDACTED_BY_LITELLM]";
    const PLACEHOLDER: &str = "{\"_redacted\": true}";
    let raw = item.get("arguments");
    if raw.and_then(Value::as_str) == Some(REDACTED) {
        return PLACEHOLDER.into();
    }
    if !raw.is_some_and(python_truthy)
        && item.get("type").and_then(Value::as_str) == Some("custom_tool_call")
    {
        let input = item.get("input").filter(|value| python_truthy(value));
        if let Some(input) = input {
            return python_json(&json!({"content": input}));
        }
        return String::new();
    }
    match raw {
        Some(Value::String(arguments)) => arguments.clone(),
        Some(Value::Null) | None => String::new(),
        Some(arguments) => python_json(arguments),
    }
}

fn transform_response_item(item: &Value) -> Result<Vec<ResponsesMessage>, ()> {
    let object = match item.as_object() {
        Some(object) => object,
        None => return Ok(Vec::new()),
    };
    let kind = object.get("type").and_then(Value::as_str);
    if kind == Some("web_search_call") {
        let mut ordered = serde_json::Map::new();
        for field in ["id", "action", "status", "type"] {
            if let Some(value) = object.get(field).filter(|value| !value.is_null()) {
                ordered.insert(field.into(), value.clone());
            }
        }
        return Ok(vec![ResponsesMessage {
            role: "assistant".into(),
            content: ResponsesContent::Text(format!(
                "Hosted web search: {}",
                serde_json::to_string(&Value::Object(ordered)).unwrap_or_default()
            )),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }]);
    }
    if kind == Some("compaction") {
        return Ok(compaction_summary(item)
            .map(|summary| ResponsesMessage {
                role: "user".into(),
                content: ResponsesContent::Text(summary),
                tool_calls: Vec::new(),
                tool_call_id: None,
            })
            .into_iter()
            .collect());
    }
    if kind == Some("reasoning") {
        let inspectable = if reasoning_text_from_content(item).is_some() {
            object.get("content").cloned()
        } else if let Some(summary) = reasoning_text_from_summary(item) {
            Some(Value::String(summary))
        } else {
            object.get("content").cloned()
        };
        let Some(inspectable) = inspectable.filter(|value| !value.is_null()) else {
            return Ok(Vec::new());
        };
        let Some(content) = transform_response_content(&inspectable)? else {
            return Ok(Vec::new());
        };
        return Ok(vec![ResponsesMessage {
            role: response_role(item),
            content,
            tool_calls: Vec::new(),
            tool_call_id: None,
        }]);
    }
    let Some(content) = object.get("content").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(content) = transform_response_content(content)? else {
        return Ok(Vec::new());
    };
    Ok(vec![ResponsesMessage {
        role: response_role(item),
        content,
        tool_calls: Vec::new(),
        tool_call_id: None,
    }])
}

fn content_is_truthy(content: &ResponsesContent) -> bool {
    match content {
        ResponsesContent::None => false,
        ResponsesContent::Text(text) => !text.is_empty(),
        ResponsesContent::Blocks(blocks) => !blocks.is_empty(),
    }
}

fn content_blocks(content: &ResponsesContent) -> Vec<ResponsesBlock> {
    match content {
        ResponsesContent::None => Vec::new(),
        ResponsesContent::Text(text) => vec![ResponsesBlock::Text(text.clone())],
        ResponsesContent::Blocks(blocks) => blocks.clone(),
    }
}

fn merge_trailing_assistant(
    messages: &mut Vec<ResponsesMessage>,
    next: &ResponsesMessage,
    hosted_search: bool,
) -> bool {
    let Some(last) = messages.last_mut() else {
        return false;
    };
    if last.role != "assistant"
        || next.role != "assistant"
        || (last.tool_calls.is_empty() && !hosted_search)
        || !next.tool_calls.is_empty()
        || matches!(next.content, ResponsesContent::None)
    {
        return false;
    }
    if !content_is_truthy(&last.content) && matches!(next.content, ResponsesContent::Text(_)) {
        last.content = next.content.clone();
        return true;
    }
    let mut blocks = content_blocks(&last.content);
    blocks.extend(content_blocks(&next.content));
    last.content = ResponsesContent::Blocks(blocks);
    true
}

fn responses_messages(data: &Value) -> Option<Vec<ResponsesMessage>> {
    let mut messages = Vec::new();
    if let Some(instructions) = data
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|instructions| !instructions.is_empty())
    {
        messages.push(ResponsesMessage {
            role: "system".into(),
            content: ResponsesContent::Text(instructions.to_owned()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    match data.get("input") {
        Some(Value::String(input)) => messages.push(ResponsesMessage {
            role: "user".into(),
            content: ResponsesContent::Text(input.clone()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }),
        Some(Value::Array(items)) => {
            for item in responses_read_items(items) {
                let kind = item.get("type").and_then(Value::as_str);
                if matches!(kind, Some("function_call" | "custom_tool_call")) {
                    let arguments = response_tool_call_arguments(item);
                    if let Some(last) = messages.last_mut()
                        && last.role == "assistant"
                    {
                        last.tool_calls.push(arguments);
                    } else {
                        messages.push(ResponsesMessage {
                            role: "assistant".into(),
                            content: ResponsesContent::None,
                            tool_calls: vec![arguments],
                            tool_call_id: None,
                        });
                    }
                    continue;
                }
                if matches!(
                    kind,
                    Some(
                        "function_call_output"
                            | "custom_tool_call_output"
                            | "computer_call_output"
                            | "tool_result"
                    )
                ) {
                    let call_id = item
                        .get("call_id")
                        .filter(|value| python_truthy(value))
                        .map(python_str)
                        .unwrap_or_default();
                    messages.push(ResponsesMessage {
                        role: "tool".into(),
                        content: tool_output_content(item.get("output")).ok()?,
                        tool_calls: Vec::new(),
                        tool_call_id: Some(call_id),
                    });
                    continue;
                }
                let converted = transform_response_item(item).ok()?;
                if converted.len() == 1
                    && merge_trailing_assistant(
                        &mut messages,
                        &converted[0],
                        kind == Some("web_search_call"),
                    )
                {
                    continue;
                }
                messages.extend(converted);
            }
        }
        _ => {}
    }
    Some(messages)
}

struct FunctionDefinition {
    name: Option<Value>,
    description: Option<Value>,
    parameters: serde_json::Map<String, Value>,
}

fn function_definitions_for_tool(tool: &Value) -> Vec<FunctionDefinition> {
    let Some(object) = tool.as_object() else {
        return Vec::new();
    };
    let definition = |value: &Value| {
        let Some(function) = value.as_object() else {
            return None;
        };
        let parameters = function
            .get("parameters")
            .filter(|value| python_truthy(value))
            .or_else(|| function.get("parametersJsonSchema"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Some(FunctionDefinition {
            name: function.get("name").cloned(),
            description: function.get("description").cloned(),
            parameters,
        })
    };
    if let Some(function) = object.get("function").filter(|value| value.is_object()) {
        return definition(function).into_iter().collect();
    }
    let declarations = match object
        .get("function_declarations")
        .filter(|value| python_truthy(value))
    {
        Some(declarations) => Some(declarations),
        None => object.get("functionDeclarations"),
    };
    if let Some(declarations) = declarations.and_then(Value::as_array) {
        return declarations.iter().filter_map(definition).collect();
    }
    let input_schema = object
        .get("input_schema")
        .filter(|value| python_truthy(value));
    let raw_parameters = input_schema.or_else(|| {
        object
            .get("parameters")
            .filter(|value| python_truthy(value))
    });
    let mut parameters = raw_parameters
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if input_schema.is_some() {
        const MAPPED: [&str; 9] = [
            "name",
            "input_schema",
            "description",
            "cache_control",
            "strict",
            "type",
            "eager_input_streaming",
            "custom",
            "defer_loading",
        ];
        for (key, value) in object {
            if !MAPPED.contains(&key.as_str()) {
                parameters.insert(key.clone(), value.clone());
            }
        }
    }
    vec![FunctionDefinition {
        name: object.get("name").cloned(),
        description: object.get("description").cloned(),
        parameters,
    }]
}

fn format_object_parameters(parameters: &serde_json::Map<String, Value>, indent: usize) -> String {
    let Some(properties) = parameters
        .get("properties")
        .and_then(Value::as_object)
        .filter(|properties| !properties.is_empty())
    else {
        return String::new();
    };
    let required = parameters
        .get("required")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines = Vec::new();
    for (key, property) in properties {
        if let Some(description) = property
            .as_object()
            .and_then(|property| property.get("description"))
            .filter(|value| python_truthy(value))
        {
            lines.push(format!("// {}", python_str(description)));
        }
        let optional = if required.is_empty()
            || required
                .iter()
                .any(|value| value.as_str() == Some(key.as_str()))
        {
            ""
        } else {
            "?"
        };
        lines.push(format!(
            "{key}{optional}: {},",
            format_parameter_type(property, indent)
        ));
    }
    let padding = " ".repeat(indent);
    lines
        .into_iter()
        .map(|line| format!("{padding}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_parameter_type(property: &Value, indent: usize) -> String {
    let Some(property) = property.as_object() else {
        return "any".into();
    };
    let kind = property.get("type").and_then(Value::as_str);
    let enum_text = || {
        property
            .get("enum")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .map(|value| format!("\"{}\"", python_str(value)))
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
    };
    match kind {
        Some("string") => enum_text().unwrap_or_else(|| "string".into()),
        Some("array") => format!(
            "{}[]",
            format_parameter_type(property.get("items").unwrap_or(&Value::Null), indent)
        ),
        Some("object") => format!("{{\n{}\n}}", format_object_parameters(property, indent + 2)),
        Some("integer" | "number") => enum_text().unwrap_or_else(|| "number".into()),
        Some("boolean") => "boolean".into(),
        Some("null") => "null".into(),
        _ => "any".into(),
    }
}

fn format_function_definitions(tools: &[Value]) -> String {
    let mut lines = vec!["namespace functions {".to_owned(), String::new()];
    for tool in tools {
        for function in function_definitions_for_tool(tool) {
            let Some(name) = function.name.filter(|value| python_truthy(value)) else {
                continue;
            };
            if let Some(description) = function.description.filter(|value| python_truthy(value)) {
                lines.push(format!("// {}", python_str(&description)));
            }
            let name = python_str(&name);
            let has_properties = function
                .parameters
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| !properties.is_empty());
            if has_properties {
                lines.push(format!("type {name} = (_: {{"));
                lines.push(format_object_parameters(&function.parameters, 0));
                lines.push("}) => any;".into());
            } else {
                lines.push(format!("type {name} = () => any;"));
            }
            lines.push(String::new());
        }
    }
    lines.push("} // namespace functions".into());
    lines.join("\n")
}

fn image_url_tokens(url: &str, detail: &str) -> u64 {
    const BASE: u64 = 85;
    const TILE: u64 = 170;
    const MAX_SHORT: u64 = 768;
    const MAX_LONG: u64 = 2000;
    const TILE_SIZE: u64 = 512;
    if detail == "low" {
        return BASE;
    }
    let (Some((_, encoded)), Some(header)) = (
        url.split_once(','),
        url.split_once(',').map(|(header, _)| header),
    ) else {
        return BASE;
    };
    if !header.starts_with("data:image/") || !header.ends_with(";base64") {
        return BASE;
    }
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
        return BASE;
    };
    let (Some(width), Some(height)) = crate::image_context::image_dimensions(&raw) else {
        return BASE;
    };
    if width == 0 || height == 0 {
        return BASE;
    }
    let (mut width, mut height) = (u64::from(width), u64::from(height));
    if width > MAX_SHORT || height > MAX_SHORT {
        let longer = width.max(height);
        let shorter = width.min(height);
        let aspect = longer as f64 / shorter as f64;
        if width <= height {
            width = MAX_SHORT;
            height = (width as f64 * aspect) as u64;
            if height > MAX_LONG {
                height = MAX_LONG;
                width = (height as f64 / aspect) as u64;
            }
        } else {
            height = MAX_SHORT;
            width = (height as f64 * aspect) as u64;
            if width > MAX_LONG {
                width = MAX_LONG;
                height = (width as f64 / aspect) as u64;
            }
        }
    }
    let tiles = width.div_ceil(TILE_SIZE) * height.div_ceil(TILE_SIZE);
    BASE + TILE * tiles
}

const AUDIO_DEFAULT_TOKENS: u64 = 300;
const AUDIO_TOKENS_PER_SECOND: f64 = 10.0;
const AUDIO_BYTES_PER_TOKEN: u64 = 1600;
const MAX_AUDIO_ESTIMATE_BYTES: u64 = 16 * 1024 * 1024;

fn mp3_sample_rate(version: u32, rate_index: usize) -> u32 {
    const SAMPLE_RATES: [[u32; 3]; 4] = [
        [11025, 12000, 8000],
        [0, 0, 0],
        [22050, 24000, 16000],
        [44100, 48000, 32000],
    ];
    SAMPLE_RATES[version as usize][rate_index]
}

fn mp3_bitrate(version: u32, bitrate_index: usize) -> u32 {
    const MPEG1_KBPS: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const MPEG2_KBPS: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    if version == 3 {
        MPEG1_KBPS[bitrate_index]
    } else {
        MPEG2_KBPS[bitrate_index]
    }
}

fn mp3_header(audio: &[u8], offset: usize) -> u32 {
    if offset + 4 <= audio.len() {
        u32::from_be_bytes([
            audio[offset],
            audio[offset + 1],
            audio[offset + 2],
            audio[offset + 3],
        ])
    } else {
        0
    }
}

fn mp3_frame_length(audio: &[u8], offset: usize) -> usize {
    let header = mp3_header(audio, offset);
    let version = (header >> 19) & 3;
    let layer = (header >> 17) & 3;
    let bitrate_index = ((header >> 12) & 15) as usize;
    let rate_index = ((header >> 10) & 3) as usize;
    let layer3_frame = (header >> 21) == 0x7FF && layer == 1 && version != 1;
    if !layer3_frame || bitrate_index == 0 || bitrate_index == 15 || rate_index == 3 {
        return 0;
    }
    let kbps = mp3_bitrate(version, bitrate_index);
    let slot_bytes = if version == 3 { 144 } else { 72 };
    let sample_rate = mp3_sample_rate(version, rate_index);
    if sample_rate == 0 {
        return 0;
    }
    let length = (slot_bytes * kbps * 1000 / sample_rate) as usize + ((header >> 9) & 1) as usize;
    if offset + length <= audio.len() {
        length
    } else {
        0
    }
}

fn id3_tag_end(audio: &[u8]) -> usize {
    if audio.len() < 10 || &audio[..3] != b"ID3" {
        return 0;
    }
    let size = ((audio[6] as usize) << 21)
        | ((audio[7] as usize) << 14)
        | ((audio[8] as usize) << 7)
        | (audio[9] as usize);
    let footer = if audio[5] & 0x10 != 0 { 10 } else { 0 };
    10 + size + footer
}

fn mp3_frames(audio: &[u8], start: usize) -> (usize, usize) {
    let mut frames = 0usize;
    let mut offset = start;
    loop {
        let length = mp3_frame_length(audio, offset);
        if length == 0 {
            break;
        }
        offset += length;
        frames += 1;
    }
    (frames, offset)
}

fn mp3_duration_seconds(audio: &[u8]) -> Option<f64> {
    let start = id3_tag_end(audio);
    if mp3_frame_length(audio, start) == 0 {
        return None;
    }
    let header = mp3_header(audio, start);
    let version = (header >> 19) & 3;
    let samples_per_frame = if version == 3 { 1152.0 } else { 576.0 };
    let rate_index = ((header >> 10) & 3) as usize;
    let sample_rate = f64::from(mp3_sample_rate(version, rate_index));
    let mono = (header >> 6) & 3 == 3;
    let side_info = if version == 3 {
        if mono { 17 } else { 32 }
    } else if mono {
        9
    } else {
        17
    };
    let protection = if (header >> 16) & 1 == 1 { 0 } else { 2 };
    let tag_start = start + 4 + protection + side_info;
    let tag = audio
        .get(tag_start..tag_start.saturating_add(12))
        .unwrap_or_default();
    if tag.len() >= 12
        && (&tag[..4] == b"Xing" || &tag[..4] == b"Info")
        && u32::from_be_bytes([tag[4], tag[5], tag[6], tag[7]]) & 1 != 0
    {
        let frames = f64::from(u32::from_be_bytes([tag[8], tag[9], tag[10], tag[11]]));
        return Some(frames * samples_per_frame / sample_rate);
    }
    let (frames, end) = mp3_frames(audio, start);
    let bitrate_index = ((header >> 12) & 15) as usize;
    let kbps = f64::from(mp3_bitrate(version, bitrate_index));
    Some(
        frames as f64 * samples_per_frame / sample_rate
            + (audio.len().saturating_sub(end) as f64) * 8.0 / (kbps * 1000.0),
    )
}

fn wav_duration_seconds(audio: &[u8]) -> Option<f64> {
    let rf64 = audio.get(..4) == Some(b"RF64");
    if audio.len() < 12 || (!rf64 && &audio[..4] != b"RIFF") || &audio[8..12] != b"WAVE" {
        return None;
    }
    let mut position = 12usize;
    let mut channels = 0u16;
    let mut sample_width = 0u16;
    let mut sample_rate = 0u32;
    let mut ds64_data_size = None;
    let mut data: Option<(usize, u64)> = None;
    while position + 8 <= audio.len() {
        let id = &audio[position..position + 4];
        let size = u32::from_le_bytes([
            audio[position + 4],
            audio[position + 5],
            audio[position + 6],
            audio[position + 7],
        ]) as usize;
        let body = position + 8;
        if rf64 && id == b"ds64" && size >= 24 && body + 24 <= audio.len() {
            ds64_data_size = Some(u64::from_le_bytes([
                audio[body + 8],
                audio[body + 9],
                audio[body + 10],
                audio[body + 11],
                audio[body + 12],
                audio[body + 13],
                audio[body + 14],
                audio[body + 15],
            ]));
        } else if id == b"fmt " && body + 16 <= audio.len() {
            channels = u16::from_le_bytes([audio[body + 2], audio[body + 3]]);
            sample_rate = u32::from_le_bytes([
                audio[body + 4],
                audio[body + 5],
                audio[body + 6],
                audio[body + 7],
            ]);
            let bits = u16::from_le_bytes([audio[body + 14], audio[body + 15]]);
            sample_width = bits.div_ceil(8);
        } else if id == b"data" {
            let declared = if rf64 && size as u32 == u32::MAX {
                ds64_data_size.unwrap_or(u64::MAX)
            } else {
                size as u64
            };
            data = Some((body, declared));
            break;
        }
        position = body.saturating_add(size).saturating_add(size & 1);
    }
    let (data_offset, data_size) = data?;
    let frame_bytes = u64::from(channels) * u64::from(sample_width);
    if frame_bytes == 0 || sample_rate == 0 {
        return None;
    }
    let available = u64::try_from(audio.len().saturating_sub(data_offset)).ok()?;
    let frames = data_size.min(available) / frame_bytes;
    Some(frames as f64 / f64::from(sample_rate))
}

fn caf_duration_seconds(audio: &[u8]) -> Option<f64> {
    if audio.len() < 8 || &audio[..4] != b"caff" {
        return None;
    }
    if u16::from_be_bytes([audio[4], audio[5]]) != 1 {
        return None;
    }
    let mut position = 8usize;
    let mut sample_rate = None;
    let mut bytes_per_packet = 0u32;
    let mut frames_per_packet = 0u32;
    let mut channels = 0u32;
    let mut packet_frames = None;
    let mut data = None;
    while position + 12 <= audio.len() {
        let id = &audio[position..position + 4];
        let raw_size = i64::from_be_bytes([
            audio[position + 4],
            audio[position + 5],
            audio[position + 6],
            audio[position + 7],
            audio[position + 8],
            audio[position + 9],
            audio[position + 10],
            audio[position + 11],
        ]);
        let body = position + 12;
        let (end, body_size) = if raw_size < 0 {
            (audio.len(), audio.len().saturating_sub(body))
        } else {
            let size = usize::try_from(raw_size).ok()?;
            let end = body.checked_add(size)?;
            if end > audio.len() {
                return None;
            }
            (end, size)
        };
        match id {
            b"desc" if body_size >= 32 => {
                let rate = f64::from_be_bytes(audio[body..body + 8].try_into().ok()?);
                if !rate.is_finite() || rate <= 0.0 {
                    return None;
                }
                sample_rate = Some(rate);
                bytes_per_packet = u32::from_be_bytes([
                    audio[body + 16],
                    audio[body + 17],
                    audio[body + 18],
                    audio[body + 19],
                ]);
                frames_per_packet = u32::from_be_bytes([
                    audio[body + 20],
                    audio[body + 21],
                    audio[body + 22],
                    audio[body + 23],
                ]);
                channels = u32::from_be_bytes([
                    audio[body + 24],
                    audio[body + 25],
                    audio[body + 26],
                    audio[body + 27],
                ]);
            }
            b"pakt" if body_size >= 24 => {
                let frames = i64::from_be_bytes(audio[body + 8..body + 16].try_into().ok()?);
                if frames >= 0 {
                    packet_frames = Some(frames as u64);
                }
            }
            b"data" if body_size >= 4 => {
                data = Some((body + 4, (body_size - 4) as u64));
            }
            _ => {}
        }
        if raw_size < 0 {
            break;
        }
        position = end;
    }
    let rate = sample_rate?;
    if channels == 0 {
        return None;
    }
    if let Some(frames) = packet_frames.filter(|frames| *frames > 0) {
        return Some(frames as f64 / rate);
    }
    let (offset, declared) = data?;
    if bytes_per_packet == 0 || frames_per_packet == 0 {
        return None;
    }
    let available = u64::try_from(audio.len().saturating_sub(offset)).ok()?;
    let packets = declared.min(available) / u64::from(bytes_per_packet);
    Some((packets * u64::from(frames_per_packet)) as f64 / rate)
}

fn au_duration_seconds(audio: &[u8]) -> Option<f64> {
    if audio.len() < 24 || &audio[..4] != b".snd" {
        return None;
    }
    let offset = u32::from_be_bytes([audio[4], audio[5], audio[6], audio[7]]) as usize;
    if offset < 24 || offset > audio.len() {
        return None;
    }
    let declared = u32::from_be_bytes([audio[8], audio[9], audio[10], audio[11]]);
    let encoding = u32::from_be_bytes([audio[12], audio[13], audio[14], audio[15]]);
    let sample_rate = u32::from_be_bytes([audio[16], audio[17], audio[18], audio[19]]);
    let channels = u32::from_be_bytes([audio[20], audio[21], audio[22], audio[23]]);
    let bits_per_sample = match encoding {
        1 | 2 | 27 => 8u32,
        3 => 16,
        4 => 24,
        5 | 6 => 32,
        7 => 64,
        23 | 24 => 4,
        25 => 3,
        26 => 5,
        _ => return None,
    };
    if sample_rate == 0 || channels == 0 {
        return None;
    }
    let available = audio.len() - offset;
    let bytes = if declared == u32::MAX {
        available
    } else {
        (declared as usize).min(available)
    };
    let frames = (bytes as u128 * 8) / (u128::from(channels) * u128::from(bits_per_sample));
    (frames > 0).then(|| frames as f64 / f64::from(sample_rate))
}

const W64_RIFF: &[u8; 16] = b"riff\x2e\x91\xcf\x11\xa5\xd6\x28\xdb\x04\xc1\x00\x00";
const W64_WAVE: &[u8; 16] = b"wave\xf3\xac\xd3\x11\x8c\xd1\x00\xc0\x4f\x8e\xdb\x8a";
const W64_FMT: &[u8; 16] = b"fmt \xf3\xac\xd3\x11\x8c\xd1\x00\xc0\x4f\x8e\xdb\x8a";
const W64_DATA: &[u8; 16] = b"data\xf3\xac\xd3\x11\x8c\xd1\x00\xc0\x4f\x8e\xdb\x8a";

fn w64_duration_seconds(audio: &[u8]) -> Option<f64> {
    if audio.len() < 40 || &audio[..16] != W64_RIFF || &audio[24..40] != W64_WAVE {
        return None;
    }
    let mut position = 40usize;
    let mut channels = 0u16;
    let mut sample_width = 0u16;
    let mut sample_rate = 0u32;
    let mut data = None;
    while position + 24 <= audio.len() {
        let id = &audio[position..position + 16];
        let size = u64::from_le_bytes(audio[position + 16..position + 24].try_into().ok()?);
        let body = position + 24;
        let body_size = if size == u64::MAX {
            u64::MAX
        } else {
            size.checked_sub(24)?
        };
        if id == W64_FMT && body_size >= 16 && body + 16 <= audio.len() {
            channels = u16::from_le_bytes([audio[body + 2], audio[body + 3]]);
            sample_rate = u32::from_le_bytes([
                audio[body + 4],
                audio[body + 5],
                audio[body + 6],
                audio[body + 7],
            ]);
            let bits = u16::from_le_bytes([audio[body + 14], audio[body + 15]]);
            sample_width = bits.div_ceil(8);
        } else if id == W64_DATA {
            data = Some((body, body_size));
            break;
        }
        let advance = usize::try_from(size.checked_add(7)? & !7).ok()?;
        position = position.checked_add(advance)?;
    }
    let (data_offset, declared) = data?;
    let frame_bytes = u64::from(channels) * u64::from(sample_width);
    if frame_bytes == 0 || sample_rate == 0 {
        return None;
    }
    let available = u64::try_from(audio.len().saturating_sub(data_offset)).ok()?;
    let frames = declared.min(available) / frame_bytes;
    Some(frames as f64 / f64::from(sample_rate))
}

fn flac_duration_seconds(audio: &[u8]) -> Option<f64> {
    let start = id3_tag_end(audio);
    let bytes = audio.get(start..)?;
    if bytes.len() < 42 || &bytes[..4] != b"fLaC" {
        return None;
    }
    let mut position = 4usize;
    while position + 4 <= bytes.len() {
        let header = bytes[position];
        let last = header & 0x80 != 0;
        let block_type = header & 0x7f;
        let size = ((bytes[position + 1] as usize) << 16)
            | ((bytes[position + 2] as usize) << 8)
            | bytes[position + 3] as usize;
        let body = position + 4;
        let end = body.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        if block_type == 0 {
            if size < 34 {
                return None;
            }
            let stream_info = &bytes[body..body + 34];
            let packed = &stream_info[10..18];
            let sample_rate = (u32::from(packed[0]) << 12)
                | (u32::from(packed[1]) << 4)
                | (u32::from(packed[2]) >> 4);
            let total_samples = (u64::from(packed[3] & 0x0f) << 32)
                | (u64::from(packed[4]) << 24)
                | (u64::from(packed[5]) << 16)
                | (u64::from(packed[6]) << 8)
                | u64::from(packed[7]);
            if sample_rate == 0 || total_samples == 0 {
                return None;
            }
            return Some(total_samples as f64 / f64::from(sample_rate));
        }
        if last {
            break;
        }
        position = end;
    }
    None
}

fn extended_80_sample_rate(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 10 {
        return None;
    }
    let exponent = (u16::from(bytes[0] & 0x7f) << 8) | u16::from(bytes[1]);
    let mantissa = u64::from_be_bytes([
        bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
    ]);
    if exponent == 0 && mantissa == 0 {
        return Some(0.0);
    }
    if exponent == 0x7fff {
        return None;
    }
    let value = (mantissa as f64) * 2f64.powi(i32::from(exponent) - 16383 - 63);
    Some(if bytes[0] & 0x80 != 0 { -value } else { value })
}

fn aiff_duration_seconds(audio: &[u8]) -> Option<f64> {
    if audio.len() < 12 || &audio[..4] != b"FORM" {
        return None;
    }
    let form = &audio[8..12];
    if form != b"AIFF" && form != b"AIFC" {
        return None;
    }
    let mut position = 12usize;
    let mut frames = None;
    let mut sample_rate = None;
    while position + 8 <= audio.len() {
        let id = &audio[position..position + 4];
        let size = u32::from_be_bytes([
            audio[position + 4],
            audio[position + 5],
            audio[position + 6],
            audio[position + 7],
        ]) as usize;
        let body = position + 8;
        if body.checked_add(size)? > audio.len() {
            return None;
        }
        if id == b"COMM" {
            if size < 18 {
                return None;
            }
            frames = Some(u64::from(u32::from_be_bytes([
                audio[body + 2],
                audio[body + 3],
                audio[body + 4],
                audio[body + 5],
            ])));
            sample_rate = extended_80_sample_rate(&audio[body + 8..body + 18]);
        }
        position = body + size + (size & 1);
    }
    let frames = frames?;
    let sample_rate = sample_rate.filter(|rate| *rate > 0.0)?;
    Some(frames as f64 / sample_rate)
}

fn ogg_duration_seconds(audio: &[u8]) -> Option<f64> {
    if audio.len() < 28 || &audio[..4] != b"OggS" {
        return None;
    }
    let mut position = 0usize;
    let mut serial = None;
    let mut sample_rate = None;
    let mut opus = false;
    let mut pre_skip = 0i64;
    let mut last_granule = None;
    while position + 27 <= audio.len() && &audio[position..position + 4] == b"OggS" {
        let granule = i64::from_le_bytes([
            audio[position + 6],
            audio[position + 7],
            audio[position + 8],
            audio[position + 9],
            audio[position + 10],
            audio[position + 11],
            audio[position + 12],
            audio[position + 13],
        ]);
        let page_serial = u32::from_le_bytes([
            audio[position + 14],
            audio[position + 15],
            audio[position + 16],
            audio[position + 17],
        ]);
        let segments = usize::from(audio[position + 26]);
        if position + 27 + segments > audio.len() {
            return None;
        }
        let table = &audio[position + 27..position + 27 + segments];
        let body_size: usize = table.iter().map(|value| usize::from(*value)).sum();
        let body = position + 27 + segments;
        if body.checked_add(body_size)? > audio.len() {
            return None;
        }
        if position == 0 {
            let packet = &audio[body..body + body_size];
            if packet.starts_with(b"\x01vorbis") {
                if packet.len() < 16 {
                    return None;
                }
                let rate = u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
                if rate == 0 {
                    return None;
                }
                sample_rate = Some(rate);
                serial = Some(page_serial);
            } else if packet.starts_with(b"OpusHead") {
                if packet.len() < 19 {
                    return None;
                }
                pre_skip = i64::from(u16::from_le_bytes([packet[10], packet[11]]));
                let input_rate =
                    u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
                sample_rate = Some(if input_rate == 0 { 48_000 } else { input_rate });
                opus = true;
                serial = Some(page_serial);
            }
        }
        if serial == Some(page_serial) && granule >= 0 {
            last_granule = Some(granule);
        }
        position = body + body_size;
    }
    let granule = last_granule?;
    if opus {
        let frames = granule.checked_sub(pre_skip)?;
        return (frames > 0).then(|| frames as f64 / 48_000.0);
    }
    let rate = sample_rate.filter(|rate| *rate > 0)?;
    (granule > 0).then(|| granule as f64 / f64::from(rate))
}

fn audio_duration_seconds(data: &str) -> Option<f64> {
    let padding = if data.ends_with("==") {
        2
    } else if data.ends_with('=') {
        1
    } else {
        0
    };
    let encoded_bytes = (data.len() as u64) * 3 / 4;
    if encoded_bytes.saturating_sub(padding) > MAX_AUDIO_ESTIMATE_BYTES {
        return None;
    }
    let audio = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    let duration = mp3_duration_seconds(&audio)
        .or_else(|| flac_duration_seconds(&audio))
        .or_else(|| aiff_duration_seconds(&audio))
        .or_else(|| ogg_duration_seconds(&audio))
        .or_else(|| caf_duration_seconds(&audio))
        .or_else(|| au_duration_seconds(&audio))
        .or_else(|| w64_duration_seconds(&audio))
        .or_else(|| wav_duration_seconds(&audio))?;
    (duration.is_finite() && duration > 0.0).then_some(duration)
}

fn audio_block_tokens(data: &str) -> u64 {
    if data.is_empty() {
        return AUDIO_DEFAULT_TOKENS;
    }
    if let Some(seconds) = audio_duration_seconds(data) {
        return ((seconds * AUDIO_TOKENS_PER_SECOND).ceil() as u64).max(1);
    }
    let estimated = (data.len() as u64) * 3 / 4 / AUDIO_BYTES_PER_TOKEN;
    estimated.max(AUDIO_DEFAULT_TOKENS)
}

fn opaque_document_tokens(data: &str) -> u64 {
    image_url_tokens(data, "auto")
}

fn file_block_tokens(file_data: Option<&str>, filename: Option<&str>) -> u64 {
    let mut tokens = 0u64;
    if let Some(filename) = filename.filter(|value| !value.is_empty()) {
        tokens += cl100k_base_singleton().count_ordinary(filename) as u64;
    }
    if let Some(file_data) = file_data.filter(|value| !value.is_empty()) {
        tokens += opaque_document_tokens(file_data);
    }
    tokens
}

fn framed_block_tokens(block: &ResponsesBlock) -> u64 {
    match block {
        ResponsesBlock::Text(text) => cl100k_base_singleton().count_ordinary(text) as u64,
        ResponsesBlock::Image { url, detail } => image_url_tokens(url, detail),
        ResponsesBlock::Audio { data } => audio_block_tokens(data),
        ResponsesBlock::File {
            file_data,
            filename,
        } => file_block_tokens(file_data.as_deref(), filename.as_deref()),
    }
}

fn responses_framed_tokens(data: &Value) -> Option<u64> {
    let messages = responses_messages(data)?;
    let mut tokens = 0u64;
    for message in &messages {
        tokens += 3 + cl100k_base_singleton().count_ordinary(&message.role) as u64;
        tokens += match &message.content {
            ResponsesContent::None => 0,
            ResponsesContent::Text(text) => cl100k_base_singleton().count_ordinary(text) as u64,
            ResponsesContent::Blocks(blocks) => blocks.iter().map(framed_block_tokens).sum(),
        };
        if let Some(tool_call_id) = &message.tool_call_id {
            let clean_id = tool_call_id
                .split_once("__thought__")
                .map_or(tool_call_id.as_str(), |(id, _)| id);
            tokens += cl100k_base_singleton().count_ordinary(clean_id) as u64;
        }
        for arguments in &message.tool_calls {
            tokens += cl100k_base_singleton().count_ordinary(arguments) as u64;
        }
    }
    tokens += 3;
    if let Some(tools) = data
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
    {
        let formatted = format_function_definitions(tools);
        let includes_system = messages.iter().any(|message| message.role == "system");
        tokens += cl100k_base_singleton().count_ordinary(&formatted) as u64 + 9;
        if includes_system {
            tokens -= 4;
        }
    }
    Some(tokens)
}

fn messages_tokens(request: &Value, messages: Value) -> u64 {
    let mut measured = Value::Object(serde_json::Map::new());
    measured["messages"] = messages;
    for field in ["system", "tools"] {
        if !request[field].is_null() {
            measured[field] = request[field].clone();
        }
    }
    estimate(&measured, None) + image_token_estimate(&measured["messages"])
}

pub(super) fn try_measure_tokens(data: &Value) -> Option<u64> {
    // Messages are measured from their serialized wire with the original
    // o200k counter.  Responses are first transformed into chat messages and
    // counted by LiteLLM's default pre-call tokenizer (cl100k_base when no
    // tokenizer model is supplied), including message and tool framing.
    if let Some(key) = payload_key(data)
        && key == "messages"
    {
        return Some(messages_tokens(data, data[key].clone()));
    }
    if let Some(input) = data.get("input").filter(|input| !input.is_null()) {
        return Some(responses_framed_tokens(data)? + image_token_estimate(input));
    }
    Some(0)
}

pub(super) fn measure_tokens(data: &Value) -> u64 {
    try_measure_tokens(data).unwrap_or(0)
}

/// Tokens the tool definitions add on top of the measured prompt for the
/// Responses surface.  Messages already include tools in their wire count.
fn schema_tokens(data: &Value) -> u64 {
    let Some(tools) = data.get("tools").filter(|tools| python_truthy(tools)) else {
        return 0;
    };
    o200k_base_singleton().count_ordinary(&python_json(tools)) as u64
}

fn try_window_measure_tokens(data: &Value) -> Option<u64> {
    let mut total = try_measure_tokens(data)?;
    if payload_key(data) != Some("messages") {
        total += schema_tokens(data);
    }
    Some(total)
}

fn window_measure_tokens(data: &Value) -> u64 {
    try_window_measure_tokens(data).unwrap_or(0)
}

pub(super) fn measured_input_tokens(data: &Value) -> Option<u64> {
    try_window_measure_tokens(data)
}

fn apply_with_window(data: &mut Value, window: u64) -> Option<WindowChange> {
    let key = payload_key(data)?;
    let original = data.clone();
    let count = try_window_measure_tokens(data)?;
    if count <= window {
        return None;
    }
    let target = ((window as f64 * TARGET_FRACTION).floor() as u64).max(1);
    let mut current = original.clone();
    let mut current_count = count;
    let mut result: Option<Value> = None;
    for _ in 0..4 {
        let Some(shorter) = shorten(&current, current_count, window, target) else {
            break;
        };
        let next = window_measure_tokens(&shorter);
        result = Some(shorter.clone());
        current = shorter;
        current_count = next;
        if next <= target {
            break;
        }
    }
    let had_result = result.is_some();
    let mut final_value = result.unwrap_or_else(|| original.clone());
    let mut after = window_measure_tokens(&final_value);
    let mut truncated = false;
    if after > window {
        if let Some(items) = final_value[key].as_array()
            && let Some(rewritten) = truncated_tail(items, after, window)
        {
            let mut candidate = final_value.clone();
            candidate[key] = Value::Array(rewritten);
            let recounted = window_measure_tokens(&candidate);
            if recounted < after {
                final_value = candidate;
                after = recounted;
                truncated = true;
            }
        }
    }
    if !had_result && !truncated {
        return None;
    }
    *data = final_value;
    Some(WindowChange {
        before: count,
        after,
        window,
        truncated,
        image_pass: false,
    })
}

fn declared_window(cfg: &Config, name: &str) -> Option<u64> {
    cfg.routes
        .iter()
        .filter(|route| route.name == name)
        .filter_map(|route| route.context)
        .filter(|window| *window > 0)
        .min()
}

fn upstream_window(cfg: &Config, name: &str) -> Option<u64> {
    cfg.routes
        .iter()
        .filter(|route| route.name == name)
        .filter_map(|route| {
            crate::model_contexts::litellm_input_context_window(&route.stored_model)
        })
        .filter(|window| *window > 0)
        .min()
}

pub(super) fn window_for(app: &Shared, cfg: &Config, name: &str) -> Option<u64> {
    if let Some(window) = declared_window(cfg, name) {
        return Some(window);
    }
    if let Some(window) = upstream_window(cfg, name) {
        return Some(window);
    }
    let mut metadata = crate::model_contexts::ListingMetadata::new(&cfg.doc, Some(&app.file));
    metadata
        .record(name)
        .map(|(window, _, _)| window)
        .filter(|window| *window > 0)
}

pub(super) fn apply(
    app: &Shared,
    cfg: &Config,
    headers: &axum::http::HeaderMap,
    body: &mut Value,
    name: &str,
) -> (Option<WindowChange>, Option<u64>) {
    let Some(window) = window_for(app, cfg, name) else {
        return (None, None);
    };
    let limit = accepted_size(name).map_or(window, |accepted| accepted.min(window));
    let Some(key) = payload_key(body) else {
        return (None, None);
    };
    let measurable = if key == "messages" {
        let mut value = json!({"messages": body[key].clone()});
        for field in ["system", "tools"] {
            if !body[field].is_null() {
                value[field] = body[field].clone();
            }
        }
        value
    } else {
        body[key].clone()
    };
    if (python_json(&measurable).len() as f64 / DENSEST_BYTES_PER_TOKEN) < limit as f64 {
        return (None, None);
    }
    let Some(before) = try_window_measure_tokens(body) else {
        return (None, None);
    };
    if before > limit {
        let image_changed = if body["input"].is_array() {
            crate::image_context::rewrite_responses_for_size(app, headers, body, 0)
        } else if body["messages"].is_array() {
            crate::image_context::rewrite_messages_for_size(app, headers, body, 0)
        } else {
            false
        };
        if image_changed {
            let after = try_window_measure_tokens(body).unwrap_or(before);
            let fitted = apply_with_window(body, limit);
            let after = fitted.as_ref().map_or(after, |change| change.after);
            return (
                Some(WindowChange {
                    before,
                    after,
                    window: limit,
                    truncated: fitted.is_some_and(|change| change.truncated),
                    image_pass: true,
                }),
                Some(after),
            );
        }
    }
    let change = apply_with_window(body, limit);
    let measured = change.map_or(before, |change| change.after);
    (change, Some(measured))
}

fn inline_image_bytes(value: &Value) -> u64 {
    // Count decoded image bytes without retaining another full copy. A
    // base64 string is three source bytes per four encoded bytes.
    fn encoded_length(value: &Value) -> usize {
        match value {
            Value::Array(items) => items.iter().map(encoded_length).sum(),
            Value::Object(values) => {
                if values
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.contains("image"))
                {
                    let encoded = values
                        .get("source")
                        .and_then(|source| source.get("data"))
                        .and_then(Value::as_str)
                        .or_else(|| {
                            let image = values.get("image_url")?;
                            let url = image
                                .as_str()
                                .or_else(|| image.get("url").and_then(Value::as_str))?;
                            url.split_once(";base64,").map(|(_, body)| body)
                        });
                    if let Some(encoded) = encoded {
                        return encoded.len();
                    }
                }
                values.values().map(encoded_length).sum()
            }
            _ => 0,
        }
    }
    ((encoded_length(value) as f64) * 0.75 * BASE64_OVERHEAD).round() as u64
}

fn payload_len(body: &Value) -> usize {
    payload_key(body)
        .and_then(|key| body[key].as_array())
        .map_or(0, Vec::len)
}

fn turn_facts(body: &Value) -> Value {
    let Some(key) = payload_key(body) else {
        return json!({});
    };
    let items = body[key].as_array().map(Vec::as_slice).unwrap_or_default();
    let current_turn = current_turn_count(key, items);
    let protected_index = protected_index(items);
    let (image_turns, image_count) = if key == "messages" {
        scan_messages_images(items)
    } else {
        scan_responses_images(items)
    };
    json!({
        "current_turn": current_turn,
        "protected_index": protected_index,
        "image_turns": image_turns,
        "image_count": image_count,
    })
}

fn current_turn_count(key: &str, items: &[Value]) -> usize {
    items
        .iter()
        .filter(|item| {
            item["role"] == "user"
                && if key == "messages" {
                    is_message_turn(item)
                        && !item["content"].as_array().is_some_and(|blocks| {
                            blocks.iter().any(|block| block["type"] == "tool_result")
                        })
                } else {
                    item["type"] == "message"
                }
        })
        .count()
}

fn message_starts_turn(item: &Value) -> bool {
    if item["role"] != "user" {
        return false;
    }
    match item.get("content") {
        Some(Value::Array(blocks)) => !blocks.iter().any(|block| block["type"] == "tool_result"),
        _ => true,
    }
}

fn image_part_url(part: &Value) -> Option<&str> {
    if part["image_url"].is_object() {
        part["image_url"]["url"].as_str()
    } else {
        part["image_url"].as_str()
    }
}

fn scan_responses_images(items: &[Value]) -> (Vec<usize>, usize) {
    let mut turn = 0_usize;
    let mut count = 0_usize;
    let mut turns = BTreeSet::new();
    for item in items {
        if item["type"] == "message" && item["role"] == "user" {
            turn += 1;
        }
        if item["type"] == "image_generation_call"
            && item["result"].as_str().is_some_and(|value| {
                !value.trim().is_empty()
                    && (value.starts_with("data:image/")
                        || base64::engine::general_purpose::STANDARD
                            .decode(value)
                            .is_ok_and(|bytes| !bytes.is_empty()))
            })
        {
            count += 1;
            turns.insert(turn);
            continue;
        }
        let field = if item["type"] == "message" {
            "content"
        } else {
            "output"
        };
        let mut item_images = 0_usize;
        for part in item[field].as_array().into_iter().flatten() {
            if image_part_url(part).is_some_and(|url| url.starts_with("data:image/")) {
                item_images += 1;
            }
        }
        if item_images > 0 {
            count += item_images;
            turns.insert(turn);
        }
    }
    (turns.into_iter().take(16).collect(), count)
}

fn scan_messages_images(items: &[Value]) -> (Vec<usize>, usize) {
    let mut turn = 0_usize;
    let mut count = 0_usize;
    let mut turns = BTreeSet::new();
    for message in items {
        if message_starts_turn(message) {
            turn += 1;
        }
        let Some(blocks) = message["content"].as_array() else {
            continue;
        };
        let first = blocks
            .iter()
            .rposition(|block| block["type"] == "tool_result")
            .map_or(0, |index| index + 1);
        for block in blocks.iter().skip(first) {
            if block["type"] == "image"
                && block["source"]["type"] == "base64"
                && block["source"]["data"].as_str().is_some_and(|value| {
                    !value.trim().is_empty()
                        && base64::engine::general_purpose::STANDARD
                            .decode(value)
                            .is_ok_and(|bytes| !bytes.is_empty())
                })
            {
                count += 1;
                turns.insert(turn);
            }
        }
    }
    (turns.into_iter().take(16).collect(), count)
}

pub(super) fn trace_elided(before: &Value, after: &Value, change: WindowChange) -> Value {
    let mut fields = json!({
        "event": "codex_context_window_elided",
        "model": before["model"],
        "window": change.window,
        "before": change.before,
        "after": change.after,
        "image_bytes_before": inline_image_bytes(before),
        "image_bytes_after": inline_image_bytes(after),
        "image_pass": change.image_pass,
        "before_facts": turn_facts(before),
        "after_facts": turn_facts(after),
        "items_before": payload_len(before),
        "items_after": payload_len(after),
    });
    if change.truncated {
        fields["truncated"] = Value::Bool(true);
    }
    if let Some(request_id) = request_id(before) {
        fields["request_id"] = Value::String(request_id);
    }
    let session = trace_session_value(before);
    if session.as_object().is_some_and(|values| !values.is_empty()) {
        fields["session"] = session;
    }
    fields
}

pub(super) fn trace_shrink_retry(
    before: &Value,
    after: &Value,
    attempt: usize,
    target: u64,
    refusal: &str,
) -> Value {
    let before_count = measure_tokens(before);
    let after_count = measure_tokens(after);
    let refusal: String = refusal.chars().take(400).collect();
    let mut result = json!({
        "event": "codex_context_window_shrink_retry",
        "model": before["model"],
        "attempt": attempt,
        "before": before_count,
        "after": after_count,
        "target": target,
        "image_bytes": inline_image_bytes(before),
        "payload_bytes": serde_json::to_vec(before).map_or(0, |bytes| bytes.len()),
        "refusal": (!refusal.is_empty()).then_some(refusal),
    });
    if let Some(request_id) = request_id(before) {
        result["request_id"] = Value::String(request_id);
    }
    let session = trace_session_value(before);
    if session.as_object().is_some_and(|values| !values.is_empty()) {
        result["session"] = session;
    }
    result
}

pub(super) fn retry_target(body: &Value, error_text: &str, attempt: usize) -> Option<u64> {
    if attempt >= RETRY_FRACTIONS.len() || !is_context_size_error(error_text) {
        return None;
    }
    let measured = measure_tokens(body);
    if measured == 0 {
        return None;
    }
    let mut target = (measured as f64 * RETRY_FRACTIONS[attempt]).floor() as u64;
    if let Some(maximum) = refusal_maximum(error_text)
        && measured >= ((maximum as f64 * 0.9).floor() as u64)
    {
        let fraction = NAMED_MAXIMUM_TARGET_FRACTIONS[attempt.min(1)];
        target = ((maximum as f64 * fraction).floor() as u64).min((measured as f64 * 0.95) as u64);
    }
    Some(target)
}

fn is_context_size_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "maximum context length",
        "context length exceeded",
        "context window exceeded",
        "exceeds the context window",
        "exceeded context window",
        "context length limit",
        "context window limit",
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "input too long",
        "too many input tokens",
        "too many prompt tokens",
        "reduce the length of the input",
        "reduce your input",
        "tokens exceeds the model",
        "tokens exceed the model",
        "context_length_exceeded",
        "context_window_exceeded",
        "max_context_length_exceeded",
        "超出模型长度上限",
        "精简对话",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn first_number(text: &str) -> Option<u64> {
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

fn refusal_maximum(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    if let Some(position) = lower.find("maximum context length") {
        return first_number(&lower[position..]);
    }
    if lower.contains("tokens") && lower.contains("maximum") {
        for (index, ch) in lower.char_indices() {
            if ch == '>' {
                if let Some(value) = first_number(&lower[index + 1..]) {
                    return Some(value);
                }
            }
        }
    }
    None
}

pub(super) fn retry_for_refusal(body: &mut Value, error_text: &str, attempt: usize) -> bool {
    if attempt >= RETRY_FRACTIONS.len() || !is_context_size_error(error_text) {
        return false;
    }
    let Some(key) = payload_key(body) else {
        return false;
    };
    let Some(items) = body[key].as_array().cloned() else {
        return false;
    };
    let measured = measure_tokens(body);
    if measured == 0 {
        return false;
    }
    let before_bytes = serde_json::to_vec(&items)
        .map(|bytes| bytes.len())
        .unwrap_or(0);
    let mut target = (measured as f64 * RETRY_FRACTIONS[attempt]).floor() as u64;
    if let Some(maximum) = refusal_maximum(error_text)
        && measured >= ((maximum as f64 * 0.9).floor() as u64)
    {
        let fraction = NAMED_MAXIMUM_TARGET_FRACTIONS[attempt.min(1)];
        target = ((maximum as f64 * fraction).floor() as u64).min((measured as f64 * 0.95) as u64);
    }
    let Some(rewritten) = fitted_items(
        &items,
        measured,
        target,
        key == "input",
        (key == "messages").then_some(body),
    ) else {
        return false;
    };
    let after_bytes = serde_json::to_vec(&rewritten)
        .map(|bytes| bytes.len())
        .unwrap_or(0);
    if before_bytes > 0 && after_bytes > ((before_bytes as f64 * 0.9) as usize) {
        return false;
    }
    body[key] = Value::Array(rewritten);
    true
}

pub(super) fn retry_for_refusal_with_images(
    app: &Shared,
    headers: &axum::http::HeaderMap,
    body: &mut Value,
    error_text: &str,
    attempt: usize,
) -> bool {
    if attempt >= RETRY_FRACTIONS.len()
        || !is_context_size_error(error_text)
        || payload_key(body).is_none()
    {
        return false;
    }
    if body["input"].is_array() || body["messages"].is_array() {
        let key = if body["input"].is_array() {
            "input"
        } else {
            "messages"
        };
        let before_bytes = serde_json::to_vec(&body[key])
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        let original = body.clone();
        let image_changed = if key == "input" {
            crate::image_context::rewrite_responses_for_size(app, headers, body, 0)
        } else {
            crate::image_context::rewrite_messages_for_size(app, headers, body, 0)
        };
        if image_changed {
            let after_bytes = serde_json::to_vec(&body[key])
                .map(|bytes| bytes.len())
                .unwrap_or(0);
            if before_bytes == 0 || after_bytes <= before_bytes * 9 / 10 {
                return true;
            }
            *body = original;
        }
    }
    retry_for_refusal(body, error_text, attempt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_pair(index: usize, chars: usize) -> Vec<Value> {
        vec![
            json!({"type":"function_call","call_id":format!("call_{index}"),"name":"shell","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":format!("call_{index}"),"output":"x".repeat(chars)}),
        ]
    }

    fn response_replay() -> Value {
        let mut items = vec![
            json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"be brief"}]}),
        ];
        items.extend(tool_pair(1, 4000));
        items.extend(tool_pair(2, 8000));
        items.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"what changed?"}]}));
        json!({"model":"m","input":items})
    }

    #[test]
    fn oversized_replay_keeps_shape_and_protects_current_turn() {
        let mut data = response_replay();
        let window = 600;
        let original_len = data["input"].as_array().unwrap().len();
        let last = data["input"].as_array().unwrap().last().cloned().unwrap();
        let change = apply_with_window(&mut data, window).unwrap();
        assert_eq!(data["input"].as_array().unwrap().len(), original_len);
        assert_eq!(data["input"].as_array().unwrap().last().unwrap(), &last);
        for item in data["input"].as_array().unwrap() {
            if item["type"] == "function_call_output" {
                assert!(
                    item["output"].as_str().unwrap().contains("elided"),
                    "{item}"
                );
            }
        }
        assert!(change.after <= window, "{change:?}");
        assert!(measure_tokens(&data) <= window);
    }

    #[test]
    fn learned_upstream_budget_caps_later_rewrites() {
        let model = "fixture-learned-context-budget-7f91";
        let mut data = response_replay();
        let measured = measure_tokens(&data);
        assert!(measured > 80);
        record_accepted_size(model, 80);
        record_accepted_size(model, 400);
        let limit = accepted_size(model).unwrap();
        assert_eq!(limit, 80);

        let change = apply_with_window(&mut data, limit).unwrap();
        assert_eq!(change.window, limit);
        assert!(measure_tokens(&data) <= limit);
    }

    #[test]
    fn context_window_trace_records_the_original_fitting_fields() {
        let mut before = response_replay();
        before["metadata"] = json!({
            "request_id":"req-context-1",
            "session_id":"thread-context-1",
            "session_title":"Fixture thread"
        });
        let original = before.clone();
        let change = apply_with_window(&mut before, 600).unwrap();
        let trace = trace_elided(&original, &before, change);
        assert_eq!(trace["event"], "codex_context_window_elided");
        assert_eq!(trace["window"], 600);
        assert_eq!(trace["before"], change.before);
        assert_eq!(trace["after"], change.after);
        assert!(trace["items_before"].as_u64().unwrap() > 0);
        assert_eq!(trace["before_facts"]["current_turn"], 1);
        assert!(trace["before_facts"]["protected_index"].as_u64().is_some());
        assert_eq!(trace["request_id"], "req-context-1");
        assert_eq!(trace["session"]["id"], "thread-context-1");
        assert_eq!(trace["session"]["name"], "Fixture thread");

        let retry = trace_shrink_retry(
            &original,
            &before,
            1,
            retry_target(
                &original,
                "prompt is too long: 1,000 tokens > 600 maximum",
                1,
            )
            .unwrap(),
            &format!("prompt is too long: {}", "x".repeat(500)),
        );
        assert_eq!(retry["event"], "codex_context_window_shrink_retry");
        assert_eq!(retry["attempt"], 1);
        assert!(retry["before"].as_u64().unwrap() > 0);
        assert!(retry["after"].as_u64().unwrap() > 0);
        assert!(retry["refusal"].as_str().unwrap().chars().count() <= 400);
        assert_eq!(retry["request_id"], "req-context-1");
    }

    #[test]
    fn codex_usage_upper_bound_uses_the_original_key_set_and_guards() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("originator", "Codex Desktop".parse().unwrap());
        let body = json!({
            "model":"public-model",
            "input":[{"role":"user","content":"hello"}],
            "instructions":"brief",
            "tools":[{"type":"function","name":"read"}],
            "stream":true,
            "proxy_server_request":{"headers":{"Originator":"Codex Desktop"}},
            "metadata":{"x-codex-window-id":"thread:1"}
        });
        let bound = input_token_upper_bound(&headers, &body).unwrap();
        let expected = serde_json::to_vec(&json!({
            "model":"public-model",
            "input":[{"role":"user","content":"hello"}],
            "instructions":"brief",
            "tools":[{"type":"function","name":"read"}],
            "metadata":{"x-codex-window-id":"thread:1"}
        }))
        .unwrap()
        .len() as u64
            + CODEX_USAGE_REQUEST_OVERHEAD_BYTES;
        assert_eq!(bound, expected);

        let mut continued = body.clone();
        continued["previous_response_id"] = json!("resp-remote");
        assert_eq!(input_token_upper_bound(&headers, &continued), None);
        let mut image = body.clone();
        image["input"] = json!([{"type":"input_image","image_url":"data:image/png;base64,eA=="}]);
        assert_eq!(input_token_upper_bound(&headers, &image), None);
        let mut no_codex = body.clone();
        no_codex.as_object_mut().unwrap().remove("metadata");
        assert_eq!(
            input_token_upper_bound(&axum::http::HeaderMap::new(), &no_codex),
            None
        );
    }

    #[test]
    fn messages_wire_uses_the_original_o200k_json_count() {
        let plain = json!({"messages":[{"role":"user","content":"hello world"}]});
        let unicode = json!({
            "messages":[{"role":"user","content":[{"type":"text","text":"你好世界"}]}],
            "tools":[{"name":"x","description":"test tool"}]
        });
        assert_eq!(measure_tokens(&plain), 17);
        assert_eq!(measure_tokens(&unicode), 44);
    }

    #[test]
    fn responses_wire_uses_the_original_message_and_tool_framing() {
        let simple = json!({"model":"m","input":"hello world"});
        let instructed = json!({
            "model":"m",
            "instructions":"be brief",
            "input":[{"role":"user","content":[{"type":"input_text","text":"hello world"}]}]
        });
        let replayed = json!({
            "model":"m",
            "input":[
                {"role":"developer","content":[{"type":"input_text","text":"be brief"}]},
                {"type":"function_call","call_id":"c1","name":"shell","arguments":"{}"},
                {"type":"function_call_output","call_id":"c1","output":"hello there"},
                {"role":"user","content":[{"type":"input_text","text":"what changed?"}]}
            ]
        });
        let tooled = json!({
            "model":"m",
            "input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}],
            "tools":[{
                "type":"function","name":"read","description":"Read a file",
                "parameters":{
                    "type":"object",
                    "properties":{
                        "path":{"type":"string","description":"File path"},
                        "limit":{"type":"integer"}
                    },
                    "required":["path"]
                }
            }]
        });
        assert_eq!(measure_tokens(&simple), 9);
        assert_eq!(measure_tokens(&instructed), 15);
        assert_eq!(measure_tokens(&replayed), 29);
        assert_eq!(measure_tokens(&tooled), 51);
        assert_eq!(measure_tokens(&json!({"model":"m","input":[]})), 3);
        assert_eq!(
            measure_tokens(&json!({"model":"m","input":"你好世界 ".repeat(30)})),
            187
        );
    }

    #[test]
    fn responses_wire_matches_tool_calls_reasoning_custom_and_compaction_framing() {
        let consecutive = json!({
            "model":"m","input":[
                {"type":"function_call","call_id":"a","name":"first","arguments":"{\"x\":1}"},
                {"type":"function_call","call_id":"b","name":"second","arguments":"{\"y\":2}"},
                {"type":"function_call_output","call_id":"a","output":"one"},
                {"type":"function_call_output","call_id":"b","output":"two"}
            ]
        });
        let reasoning = json!({
            "model":"m","input":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"thought about it"}],"content":[{"type":"output_text","text":"visible reason"}]},
                {"role":"assistant","content":[{"type":"output_text","text":"answer"}]},
                {"role":"user","content":"next"}
            ]
        });
        let summary_only = json!({
            "model":"m","input":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"thought hard"}]},
                {"role":"user","content":"go"}
            ]
        });
        let custom = json!({
            "model":"m","input":[
                {"type":"custom_tool_call","call_id":"c","name":"patch","input":"hello"},
                {"type":"custom_tool_call_output","call_id":"c","output":[{"type":"input_text","text":"done"}]}
            ]
        });
        let compaction = json!({
            "model":"m","input":[
                {"type":"message","role":"developer","content":"keep dev"},
                {"type":"message","role":"user","content":"old"},
                {"type":"compaction","encrypted_content":"{\"type\":\"compaction\",\"content\":\"earlier summary\"}"},
                {"type":"message","role":"user","content":"new"}
            ]
        });
        let web = json!({
            "model":"m","input":[
                {"type":"web_search_call","id":"ws1","status":"completed","action":{"type":"search","query":"rust"}},
                {"role":"user","content":"next"}
            ]
        });
        assert_eq!(measure_tokens(&consecutive), 29);
        assert_eq!(measure_tokens(&reasoning), 19);
        assert_eq!(measure_tokens(&summary_only), 14);
        assert_eq!(measure_tokens(&custom), 19);
        assert_eq!(measure_tokens(&compaction), 21);
        assert_eq!(measure_tokens(&web), 43);
    }

    #[test]
    fn responses_wire_formats_nested_tools_and_prices_images_like_litellm() {
        let nested = json!({
            "model":"m","input":"hi","tools":[
                {
                    "type":"function","name":"outer","description":"Outer",
                    "parameters":{
                        "type":"object",
                        "properties":{
                            "nested":{"type":"object","description":"Nested obj","properties":{"child":{"type":"number"},"ok":{"type":"boolean"}}},
                            "choice":{"type":"string","enum":["a","b"]},
                            "items":{"type":"array","items":{"type":"integer"}}
                        },
                        "required":["nested","choice"]
                    }
                },
                {"type":"function","name":"none","description":"No args","parameters":{"type":"object","properties":{}}}
            ]
        });
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
        let tool_image = json!({
            "model":"m","input":[
                {"type":"function_call","call_id":"c","name":"view","arguments":"{}"},
                {"type":"function_call_output","call_id":"c","output":[
                    {"type":"input_text","text":"caption"},
                    {"type":"input_image","image_url":format!("data:image/png;base64,{image}")}
                ]}
            ]
        });
        assert_eq!(measure_tokens(&nested), 79);
        assert_eq!(responses_framed_tokens(&tool_image).unwrap(), 269);
        assert_eq!(measure_tokens(&tool_image), 355);
    }

    #[test]
    fn inline_images_are_priced_by_pixels_or_base64_fallback_once() {
        let mut png = vec![0_u8; 24];
        png[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        png[16..20].copy_from_slice(&120_u32.to_be_bytes());
        png[20..24].copy_from_slice(&90_u32.to_be_bytes());
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let responses = json!([{
            "type":"message","role":"user","content":[
                {"type":"input_image","image_url":format!("data:image/png;base64,{encoded}")}
            ]
        }]);
        let messages = json!([{
            "role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":encoded}}
            ]
        }]);
        let expected =
            u64::from(120_u32 * 90).div_ceil(IMAGE_PIXELS_PER_TOKEN) + IMAGE_TILE_OVERHEAD_TOKENS;
        assert_eq!(image_token_estimate(&responses), expected);
        assert_eq!(image_token_estimate(&messages), expected);

        let unknown = base64::engine::general_purpose::STANDARD.encode(vec![0_u8; 750]);
        let fallback = json!([{
            "role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":unknown}}
            ]
        }]);
        assert_eq!(image_token_estimate(&fallback), 400);
    }

    #[test]
    fn long_inline_image_base64_and_thinking_signatures_do_not_inflate_text_count() {
        let mut png = vec![0_u8; 24];
        png[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        png[16..20].copy_from_slice(&120_u32.to_be_bytes());
        png[20..24].copy_from_slice(&90_u32.to_be_bytes());
        let short = base64::engine::general_purpose::STANDARD.encode(&png);
        png.resize(80_000, 0);
        let long = base64::engine::general_purpose::STANDARD.encode(&png);
        let payload = |encoded: &str| {
            json!({"messages":[{"role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":encoded}}
            ]}]})
        };
        assert_eq!(
            measure_tokens(&payload(&short)),
            measure_tokens(&payload(&long))
        );

        let signed = "A".repeat(120_000);
        let with_signature = json!({"messages":[{"role":"assistant","content":[
            {"type":"thinking","thinking":"brief","signature":signed}
        ]}]});
        let empty_signature = json!({"messages":[{"role":"assistant","content":[
            {"type":"thinking","thinking":"brief","signature":""}
        ]}]});
        assert_eq!(
            measure_tokens(&with_signature),
            measure_tokens(&empty_signature)
        );
        assert!(joined_text(&with_signature) == joined_text(&empty_signature));
        assert!(joined_text(&with_signature).contains("brief"));
        assert_eq!(joined_text(&payload(&short)), joined_text(&payload(&long)));
        assert!(joined_text(&payload(&long)).contains("image/png"));
        assert!(
            joined_text(&json!({"type":"tool_use","input":{"signature":"visible"}}))
                .contains("visible")
        );
    }

    #[test]
    fn nested_tool_result_image_is_charged_as_base64_prose_once() {
        let mut png = vec![0_u8; 24];
        png[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        png[16..20].copy_from_slice(&120_u32.to_be_bytes());
        png[20..24].copy_from_slice(&90_u32.to_be_bytes());
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let nested = json!([{
            "role":"user","content":[{
                "type":"tool_result","tool_use_id":"toolu_1","content":[
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":encoded}}
                ]
            }]
        }]);
        assert_eq!(image_token_estimate(&nested), encoded.len() as u64);
    }

    #[test]
    fn tiny_window_drops_call_and_output_as_a_pair() {
        let mut data = response_replay();
        let last = data["input"].as_array().unwrap().last().cloned().unwrap();
        apply_with_window(&mut data, 80).unwrap();
        let items = data["input"].as_array().unwrap();
        let calls: BTreeSet<_> = items
            .iter()
            .filter(|item| item["type"] == "function_call")
            .filter_map(|item| item["call_id"].as_str())
            .collect();
        let outputs: BTreeSet<_> = items
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .filter_map(|item| item["call_id"].as_str())
            .collect();
        assert_eq!(calls, outputs);
        assert_eq!(items.last().unwrap(), &last);
    }

    #[test]
    fn message_body_marker_replaces_text_without_duplication() {
        let item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"z".repeat(5000)}]});
        let updated = replace_text(&item["content"], "MARKER").unwrap();
        assert_eq!(updated[0]["text"], "MARKER");
        assert_eq!(updated[0]["type"], "output_text");
        assert!(!updated[0].as_object().unwrap().contains_key("output_text"));
    }

    #[test]
    fn growing_messages_keeps_fitted_prefix_until_the_next_exchange_batch() {
        let mut messages = vec![json!({"role":"user","content":"start"})];
        let mut previous: Vec<Value> = Vec::new();
        let mut boundaries = Vec::new();
        for step in 0..360 {
            let id = format!("read_{step}");
            messages.extend([
                json!({"role":"assistant","content":[
                    {"type":"thinking","thinking":"read file","signature":format!("sig_{step}")},
                    {"type":"tool_use","id":id,"name":"Read","input":{"path":"a"}}
                ]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"line of output\n".repeat(40)}]}),
                json!({"role":"system","content":format!("step {step} complete")}),
            ]);
            if step < 345 {
                continue;
            }
            let mut data = json!({"model":"m","system":"instructions","messages":messages});
            let change = apply_with_window(&mut data, 40_000).unwrap();
            assert!(change.after <= 36_000, "{change:?}");
            let sent = data["messages"].as_array().unwrap();
            assert_eq!(sent[0], messages[0]);
            assert_eq!(sent[sent.len() - 3..], messages[messages.len() - 3..]);
            let dropped = messages.len() - sent.len();
            assert!(dropped > 0 && dropped % 2 == 0);
            let first = dropped / 2;
            for index in 0..first {
                assert_eq!(sent[index + 1], messages[3 * index + 3]);
            }
            for index in first..=step {
                let offset = first + 1 + 3 * (index - first);
                assert_eq!(sent[offset], messages[3 * index + 1]);
                assert_eq!(
                    sent[offset + 1]["content"][0]["tool_use_id"],
                    format!("read_{index}")
                );
            }
            if boundaries.last() == Some(&first) {
                assert_eq!(previous[..previous.len() - 3], sent[..previous.len() - 3]);
            }
            boundaries.push(first);
            previous = sent.clone();
        }
        assert!(boundaries.is_sorted());
        let unique = boundaries.iter().collect::<BTreeSet<_>>().len();
        assert!(
            unique > 1 && unique * 2 < boundaries.len(),
            "{boundaries:?}"
        );
    }

    #[test]
    fn messages_wire_elides_tool_output_and_preserves_exchange_shape() {
        let mut data = json!({"model":"m","messages":[
            {"role":"user","content":[{"type":"text","text":"inspect the repository"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"path":"a"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"x".repeat(30000)}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"toolu_2","name":"Read","input":{"path":"b"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_2","content":"y".repeat(30000)},{"type":"text","text":"what changed?"}]}
        ]});
        let before = measure_tokens(&data);
        let window = before * 4 / 5;
        let original_len = data["messages"].as_array().unwrap().len();
        let original_current = data["messages"][4].clone();
        apply_with_window(&mut data, window).unwrap();
        assert!(measure_tokens(&data) <= window);
        let messages = data["messages"].as_array().unwrap();
        assert_eq!(messages.len(), original_len);
        assert_eq!(messages[1]["content"][0]["id"], "toolu_1");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_1");
        assert!(
            messages[2]["content"][0]["content"]
                .as_str()
                .unwrap()
                .contains("elided")
        );
        assert_eq!(messages[4], original_current);
    }

    #[test]
    fn truncation_marker_names_removed_chars_without_product_branding() {
        let text = "x".repeat(30000);
        let cut = truncated_text(&text, 8000, "message").unwrap();
        assert!(cut.contains("[context truncated: "));
        assert!(cut.contains("characters of this message were removed"));
        assert!(cut.contains("the beginning and the end of it are kept]"));
        assert!(!cut.to_ascii_lowercase().contains("young"));
    }

    #[test]
    fn tail_truncation_cuts_only_the_overrun_inside_protected_turn() {
        let mut data = json!({"model":"m","messages":[
            {"role":"user","content":[{"type":"text","text":"first"}]},
            {"role":"assistant","content":[{"type":"text","text":"y".repeat(30000)}]}
        ]});
        let window = measure_tokens(&data) / 2;
        let change = apply_with_window(&mut data, window).unwrap();
        assert!(change.truncated);
        assert!(data.to_string().contains("context truncated:"));
    }

    #[test]
    fn refusal_error_parsers_and_shrink_ladder_work() {
        assert_eq!(
            refusal_maximum("prompt is too long: 1048636 tokens > 1048576 maximum"),
            Some(1_048_576)
        );
        assert_eq!(
            refusal_maximum("This model's maximum context length is 131,072 tokens."),
            Some(131_072)
        );
        assert_eq!(refusal_maximum("prompt is too long"), None);
        assert!(is_context_size_error("prompt is too long"));
        assert!(!is_context_size_error("401 invalid api key"));
        let mut data = response_replay();
        let before = measure_tokens(&data);
        assert!(retry_for_refusal(&mut data, "prompt is too long", 0));
        assert!(measure_tokens(&data) < before);
        assert!(!retry_for_refusal(&mut data, "401 invalid api key", 0));
    }

    #[test]
    fn declared_window_uses_the_smallest_declared_sibling() {
        let cfg = Config::parse(
            r#"
general_settings: {master_key: client}
providers:
  p: {enabled: true, api_keys: [{name: k, value: v}]}
model_list:
  - model_name: m
    litellm_params: {model: openai/a}
    model_info: {provider: p, id: aaaaaaaa, max_input_tokens: 1000}
  - model_name: m
    litellm_params: {model: openai/b}
    model_info: {provider: p, id: bbbbbbbb, max_input_tokens: 2000}
"#,
        )
        .unwrap();
        assert_eq!(declared_window(&cfg, "m"), Some(1000));
    }

    #[test]
    fn responses_wire_prices_input_file_and_input_audio_like_litellm() {
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36_u32 + 8000).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&8000_u32.to_le_bytes());
        wav.extend_from_slice(&8000_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&8_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&8000_u32.to_le_bytes());
        wav.extend_from_slice(&vec![0x80_u8; 8000]);
        let wav_data = base64::engine::general_purpose::STANDARD.encode(wav);
        let count = |part: Value| {
            measure_tokens(&json!({
                "model":"m",
                "input":[{"role":"user","content":[part]}]
            }))
        };
        assert_eq!(count(json!({"type":"input_text","text":"hello"})), 8);
        assert_eq!(count(json!({"type":"input_file","file_id":"file-123"})), 7);
        assert_eq!(count(json!({"type":"input_file","file_data":"hello"})), 92);
        assert_eq!(count(json!({"type":"input_file","filename":"a.txt"})), 9);
        assert_eq!(
            count(json!({"type":"input_file","filename":"a.txt","file_data":"hello"})),
            94
        );
        assert_eq!(
            count(json!({"type":"input_file","file_url":"https://example.com/a.txt"})),
            7
        );
        assert_eq!(count(json!({"type":"input_file"})), 7);
        assert_eq!(
            count(json!({"type":"input_file","file":{"file_data":"hello","filename":"a.txt"}})),
            94
        );
        assert_eq!(
            count(json!({
                "type":"input_file",
                "file_data":format!("data:image/png;base64,{image}")
            })),
            262
        );
        assert_eq!(
            count(json!({"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}})),
            307
        );
        assert_eq!(
            count(json!({"type":"input_audio","input_audio":{"data":"","format":"mp3"}})),
            307
        );
        assert_eq!(
            count(json!({"type":"input_audio","input_audio":{"data":"sample","format":"wav"}})),
            307
        );
        assert_eq!(
            count(json!({"type":"input_audio","input_audio":{"data":wav_data,"format":"wav"}})),
            17
        );
        let mut mp3 = Vec::new();
        let mut frame = vec![0_u8; 417];
        frame[..4].copy_from_slice(&0xFFFB_90C0_u32.to_be_bytes());
        for _ in 0..10 {
            mp3.extend_from_slice(&frame);
        }
        let mp3_data = base64::engine::general_purpose::STANDARD.encode(mp3);
        assert_eq!(
            count(json!({"type":"input_audio","input_audio":{"data":mp3_data,"format":"mp3"}})),
            10
        );
        assert_eq!(
            measure_tokens(&json!({
                "model":"m",
                "input":[{"role":"user","content":[
                    {"type":"input_text","text":"hello"},
                    {"type":"input_file","file_data":"hello"}
                ]}]
            })),
            93
        );
        assert_eq!(
            measure_tokens(&json!({
                "model":"m",
                "input":[
                    {"type":"function_call","call_id":"c","name":"f","arguments":"{}"},
                    {"type":"function_call_output","call_id":"c","output":[
                        {"type":"input_file","file_data":"hello"}
                    ]}
                ]
            })),
            98
        );
        assert_eq!(
            measure_tokens(&json!({
                "model":"m",
                "input":[
                    {"type":"custom_tool_call","call_id":"c","name":"f","input":"{}"},
                    {"type":"custom_tool_call_output","call_id":"c","output":[
                        {"type":"input_audio","input_audio":{"data":"ZmFrZQ==","format":"mp3"}}
                    ]}
                ]
            })),
            317
        );
    }

    #[test]
    fn responses_window_count_adds_the_original_schema_layer() {
        let tools = json!([{
            "type":"function","name":"read","description":"Read a file",
            "parameters":{
                "type":"object",
                "properties":{
                    "path":{"type":"string","description":"File path"},
                    "limit":{"type":"integer"}
                },
                "required":["path"]
            }
        }]);
        let tooled = json!({
            "model":"m",
            "input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}],
            "tools":tools.clone()
        });
        assert_eq!(schema_tokens(&tooled), 67);
        assert_eq!(
            schema_tokens(&json!({
                "tools":[{
                    "type":"function","name":"search",
                    "description":"搜索文件内容\n带换行 \"引号\" \\path",
                    "parameters":{
                        "type":"object",
                        "properties":{"query":{"type":"string","description":"查询"}}
                    }
                }]
            })),
            60
        );
        let measured = measure_tokens(&tooled);
        assert_eq!(window_measure_tokens(&tooled), measured + 67);

        let messages = json!({
            "messages":[{"role":"user","content":"hello world"}],
            "tools":tools
        });
        assert_eq!(window_measure_tokens(&messages), measure_tokens(&messages));
        assert_eq!(
            measured_input_tokens(&tooled),
            Some(measure_tokens(&tooled) + 67)
        );
        assert_eq!(
            measured_input_tokens(&messages),
            Some(measure_tokens(&messages))
        );

        let mut data = json!({
            "model":"m",
            "input":[
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"x".repeat(1200)}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}
            ],
            "tools":tools
        });
        let measured = measure_tokens(&data);
        let layered = window_measure_tokens(&data);
        assert_eq!(layered, measured + schema_tokens(&data));
        assert!(schema_tokens(&data) > 0);
        let window = layered - 1;
        assert!(measured <= window);
        let change = apply_with_window(&mut data, window)
            .expect("the schema layer puts this request over the window");
        assert_eq!(change.before, layered);
        assert!(window_measure_tokens(&data) <= window);
    }

    #[test]
    fn malformed_responses_media_makes_the_count_unavailable() {
        for part in [
            json!({"type":"input_audio"}),
            json!({"type":"input_audio","input_audio":{"data":"ZmFrZQ=="}}),
            json!({"type":"input_audio","input_audio":{"data":123,"format":"mp3"}}),
            json!({"type":"input_file","file_data":123}),
            json!({"type":"input_file","file":Value::Null}),
            json!({"type":"input_file","file":"not-a-file"}),
            json!({"type":"input_image"}),
        ] {
            let mut data = json!({
                "model":"m",
                "input":[{"type":"message","role":"user","content":[part]}]
            });
            let original = data.clone();
            assert!(
                try_measure_tokens(&data).is_none(),
                "malformed media must skip the pass: {data}"
            );
            assert!(apply_with_window(&mut data, 80).is_none());
            assert_eq!(data, original);
        }
    }

    #[test]
    fn soundfile_container_durations_price_like_the_original() {
        let count = |bytes: &[u8]| {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            measure_tokens(&json!({
                "model":"m",
                "input":[{"role":"user","content":[
                    {"type":"input_audio","input_audio":{"data":data,"format":"wav"}}
                ]}]
            }))
        };
        assert_eq!(
            count(include_bytes!(
                "../../tests/fixtures/context_window/audio_1s.flac"
            )),
            17
        );
        assert_eq!(
            count(include_bytes!(
                "../../tests/fixtures/context_window/audio_350ms.ogg"
            )),
            11
        );
        assert_eq!(
            count(include_bytes!(
                "../../tests/fixtures/context_window/audio_250ms.opus"
            )),
            10
        );
        assert_eq!(
            count(include_bytes!(
                "../../tests/fixtures/context_window/audio_550ms.aiff"
            )),
            13
        );
        for audio in [
            &include_bytes!("../../tests/fixtures/context_window/audio_100ms.caf")[..],
            &include_bytes!("../../tests/fixtures/context_window/audio_100ms.alac.caf")[..],
            &include_bytes!("../../tests/fixtures/context_window/audio_100ms.au")[..],
            &include_bytes!("../../tests/fixtures/context_window/audio_100ms.ulaw.au")[..],
            &include_bytes!("../../tests/fixtures/context_window/audio_100ms.w64")[..],
            &include_bytes!("../../tests/fixtures/context_window/audio_100ms.rf64")[..],
            &include_bytes!("../../tests/fixtures/context_window/audio_100ms.wavex")[..],
        ] {
            assert_eq!(count(audio), 8);
        }
    }

    fn pcm_fmt(rate: u32, channels: u16, bits: u16) -> Vec<u8> {
        let bytes = bits.div_ceil(8);
        let mut body = vec![0u8; 16];
        body[..2].copy_from_slice(&1u16.to_le_bytes());
        body[2..4].copy_from_slice(&channels.to_le_bytes());
        body[4..8].copy_from_slice(&rate.to_le_bytes());
        body[8..12].copy_from_slice(&(rate * u32::from(channels) * u32::from(bytes)).to_le_bytes());
        body[12..14].copy_from_slice(&(channels * bytes).to_le_bytes());
        body[14..16].copy_from_slice(&bits.to_le_bytes());
        body
    }

    fn caf_pcm_fixture(rate: u32, frames: usize) -> Vec<u8> {
        let audio = vec![0u8; frames * 2];
        let mut out = b"caff\x00\x01\x00\x00".to_vec();
        out.extend_from_slice(b"desc");
        out.extend_from_slice(&32i64.to_be_bytes());
        out.extend_from_slice(&f64::from(rate).to_be_bytes());
        out.extend_from_slice(b"lpcm");
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&16u32.to_be_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&((4 + audio.len()) as i64).to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&audio);
        out
    }

    fn caf_alac_fixture(rate: u32, frames: u64) -> Vec<u8> {
        let mut out = b"caff\x00\x01\x00\x00".to_vec();
        out.extend_from_slice(b"desc");
        out.extend_from_slice(&32i64.to_be_bytes());
        out.extend_from_slice(&f64::from(rate).to_be_bytes());
        out.extend_from_slice(b"alac");
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&4096u32.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"pakt");
        out.extend_from_slice(&24i64.to_be_bytes());
        out.extend_from_slice(&2i64.to_be_bytes());
        out.extend_from_slice(&(frames as i64).to_be_bytes());
        out.extend_from_slice(&0i32.to_be_bytes());
        out.extend_from_slice(&0i32.to_be_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&4i64.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out
    }

    fn au_fixture(rate: u32, encoding: u32, bytes: usize, declared: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + bytes);
        out.extend_from_slice(b".snd");
        out.extend_from_slice(&24u32.to_be_bytes());
        out.extend_from_slice(&declared.to_be_bytes());
        out.extend_from_slice(&encoding.to_be_bytes());
        out.extend_from_slice(&rate.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.resize(24 + bytes, 0);
        out
    }

    fn w64_fixture(rate: u32, frames: usize) -> Vec<u8> {
        let audio = vec![0u8; frames * 2];
        let mut out = Vec::new();
        out.extend_from_slice(W64_RIFF);
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(W64_WAVE);
        out.extend_from_slice(W64_FMT);
        out.extend_from_slice(&40u64.to_le_bytes());
        out.extend_from_slice(&pcm_fmt(rate, 1, 16));
        out.extend_from_slice(W64_DATA);
        out.extend_from_slice(&((24 + audio.len()) as u64).to_le_bytes());
        out.extend_from_slice(&audio);
        while out.len() % 8 != 0 {
            out.push(0);
        }
        let total = out.len() as u64;
        out[16..24].copy_from_slice(&total.to_le_bytes());
        out
    }

    fn rf64_fixture(rate: u32, frames: usize) -> Vec<u8> {
        let audio = vec![0u8; frames * 2];
        let mut out = b"RF64\xff\xff\xff\xffWAVE".to_vec();
        out.extend_from_slice(b"ds64");
        out.extend_from_slice(&28u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&(audio.len() as u64).to_le_bytes());
        out.extend_from_slice(&(frames as u64).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&pcm_fmt(rate, 1, 16));
        out.extend_from_slice(&[0u8; 24]);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&audio);
        out
    }

    #[test]
    fn additional_soundfile_containers_match_libsndfile_durations() {
        let caf = caf_pcm_fixture(8000, 1000);
        assert_eq!(caf_duration_seconds(&caf), Some(0.125));
        assert_eq!(
            caf_duration_seconds(&caf_alac_fixture(8000, 1000)),
            Some(0.125)
        );

        let au = au_fixture(8000, 3, 2000, 2000);
        assert_eq!(au_duration_seconds(&au), Some(0.125));
        let unknown = au_fixture(8000, 3, 2000, u32::MAX);
        assert_eq!(au_duration_seconds(&unknown), Some(0.125));
        let g723 = au_fixture(8000, 25, 765, 765);
        assert_eq!(au_duration_seconds(&g723), Some(0.255));

        let w64 = w64_fixture(8000, 1000);
        assert_eq!(w64_duration_seconds(&w64), Some(0.125));
        assert_eq!(
            w64_duration_seconds(&w64[..104 + 396]),
            Some(198.0 / 8000.0)
        );

        let rf64 = rf64_fixture(8000, 1000);
        assert_eq!(wav_duration_seconds(&rf64), Some(0.125));
        assert_eq!(
            wav_duration_seconds(&rf64[..104 + 396]),
            Some(198.0 / 8000.0)
        );

        let wav = {
            let audio = vec![0u8; 2000];
            let mut out = b"RIFF\x00\x00\x00\x00WAVEfmt ".to_vec();
            out.extend_from_slice(&40u32.to_le_bytes());
            out.extend_from_slice(&pcm_fmt(8000, 1, 16));
            out.extend_from_slice(&[0u8; 24]);
            out.extend_from_slice(b"data");
            out.extend_from_slice(&(audio.len() as u32).to_le_bytes());
            out.extend_from_slice(&audio);
            out
        };
        assert_eq!(wav_duration_seconds(&wav), Some(0.125));

        let ogg = include_bytes!("../../tests/fixtures/context_window/audio_350ms.ogg");
        let mut chained = ogg.to_vec();
        chained.extend_from_slice(ogg);
        assert_eq!(ogg_duration_seconds(&chained), ogg_duration_seconds(ogg));
    }
}
