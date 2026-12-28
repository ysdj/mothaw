//! Classification and compatibility helpers for Responses stream terminals.
//!
//! These mirror the original proxy's terminal predicates: which frames close a
//! Responses turn, how an incomplete terminal states its reason, and whether a
//! completed response carries output the client can act on.

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const ITEM_CAP_CONTINUATION_TEXT: &str = "The task is unfinished. Continue the original request from the progress so far without repeating completed work.";
pub(super) const TOOL_OUTPUT_LIMIT_CONTINUATION_TEXT: &str = "The output limit interrupted a tool call before it ran. Continue the task with smaller calls, preserving completed work.";

const ITEM_CAP_REASONS: &[&str] = &[
    "max_messages",
    "max_input_items",
    "max_items",
    "too_many_messages",
    "too_many_items",
];

const OUTPUT_LIMIT_REASONS: &[&str] = &[
    "length",
    "max_completion_tokens",
    "max_output_tokens",
    "max_tokens",
];

pub(super) fn is_tool_call(item: &Value) -> bool {
    let kind = item["type"].as_str().unwrap_or_default();
    matches!(
        kind,
        "function_call"
            | "tool_search_call"
            | "web_search_call"
            | "custom_tool_call"
            | "tool_call"
            | "computer_call"
            | "image_generation_call"
    ) || kind.ends_with("_call")
        || kind.contains("tool_call")
}

pub(super) fn is_unfinished_client_call(item: &Value) -> bool {
    item.is_object()
        && matches!(
            item["type"].as_str(),
            Some("function_call" | "custom_tool_call")
        )
        && matches!(item["status"].as_str(), Some("incomplete" | "in_progress"))
}

fn response_status(value: &Value) -> String {
    value["response"]["status"]
        .as_str()
        .or_else(|| value["status"].as_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The terminal shapes that close a Responses turn.
///
/// The original accepts both the current `response.completed` event and a
/// legacy `type: "response"` frame whose response states `status:
/// "completed"`.
pub(super) fn is_completed_event(value: &Value) -> bool {
    match value["type"].as_str().unwrap_or_default() {
        "response.completed" => true,
        "response" => response_status(value) == "completed",
        _ => false,
    }
}

pub(super) fn is_incomplete_terminal(value: &Value) -> bool {
    matches!(
        value["type"].as_str().unwrap_or_default(),
        "response.failed" | "response.incomplete" | "response.cancelled"
    ) || matches!(
        response_status(value).as_str(),
        "failed" | "incomplete" | "cancelled"
    )
}

pub(super) fn is_item_cap_reason(reason: &str) -> bool {
    ITEM_CAP_REASONS.contains(&reason)
}

pub(super) fn is_output_limit_reason(reason: &str) -> bool {
    OUTPUT_LIMIT_REASONS.contains(&reason)
}

fn contains_output_reason_token(haystack: &str, needle: &str) -> bool {
    haystack.match_indices(needle).any(|(index, matched)| {
        let before = haystack[..index]
            .chars()
            .next_back()
            .is_none_or(|character| !(character.is_ascii_alphanumeric() || character == '_'));
        let end = index + matched.len();
        let after = haystack[end..]
            .chars()
            .next()
            .is_none_or(|character| !(character.is_ascii_alphanumeric() || character == '_'));
        before && after
    })
}

fn separator(character: char) -> bool {
    character.is_whitespace() || matches!(character, '_' | '-')
}

fn context_length_in_text(lowered: &str) -> bool {
    let has_context_after = |prefix: &str, minimum_separators: usize| {
        lowered.match_indices(prefix).any(|(index, matched)| {
            let tail = &lowered[index + matched.len()..];
            let mut offset = 0usize;
            let mut count = 0usize;
            for character in tail.chars() {
                if !separator(character) {
                    break;
                }
                offset += character.len_utf8();
                count += 1;
            }
            if count < minimum_separators {
                return false;
            }
            tail[offset..].starts_with("context")
        })
    };
    // context[\s_-]*(length|window|limit)
    let context_noun = lowered.match_indices("context").any(|(index, matched)| {
        let tail = &lowered[index + matched.len()..];
        let mut offset = 0usize;
        for character in tail.chars() {
            if !separator(character) {
                break;
            }
            offset += character.len_utf8();
        }
        ["length", "window", "limit"]
            .iter()
            .any(|noun| tail[offset..].starts_with(noun))
    });
    // (maximum|exceed|exceeds|exceeded)[\s_-]+context
    let max_context = ["maximum", "exceeds", "exceeded", "exceed"]
        .iter()
        .any(|prefix| has_context_after(prefix, 1));
    // (input|prompt)[\s_-]*length
    let input_length = ["input", "prompt"].iter().any(|prefix| {
        lowered.match_indices(prefix).any(|(index, matched)| {
            let tail = &lowered[index + matched.len()..];
            let mut offset = 0usize;
            for character in tail.chars() {
                if !separator(character) {
                    break;
                }
                offset += character.len_utf8();
            }
            tail[offset..].starts_with("length")
        })
    });
    // reduce[\s_-]+(?:the[\s_-]+)?length
    let reduce_length = lowered.match_indices("reduce").any(|(index, matched)| {
        let mut tail = &lowered[index + matched.len()..];
        let mut offset = 0usize;
        let mut count = 0usize;
        for character in tail.chars() {
            if !separator(character) {
                break;
            }
            offset += character.len_utf8();
            count += 1;
        }
        if count == 0 {
            return false;
        }
        tail = &tail[offset..];
        if tail.starts_with("the") {
            let after_the = &tail[3..];
            let mut the_offset = 0usize;
            let mut the_count = 0usize;
            for character in after_the.chars() {
                if !separator(character) {
                    break;
                }
                the_offset += character.len_utf8();
                the_count += 1;
            }
            if the_count > 0 {
                tail = &after_the[the_offset..];
            }
        }
        tail.starts_with("length")
    });
    context_noun || max_context || input_length || reduce_length
}

pub(super) fn output_limit_reason_from_text(value: &str) -> Option<&'static str> {
    let lowered = value.trim().to_ascii_lowercase();
    if lowered.is_empty() || context_length_in_text(&lowered) {
        return None;
    }
    OUTPUT_LIMIT_REASONS
        .iter()
        .copied()
        .find(|reason| contains_output_reason_token(&lowered, reason))
}

fn reason_from_candidate(candidate: &Value) -> Option<String> {
    match candidate {
        Value::Object(object) => {
            for key in ["reason", "code", "type"] {
                if let Some(value) = object.get(key).and_then(Value::as_str) {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_ascii_lowercase());
                    }
                }
            }
            for key in ["message", "detail"] {
                if let Some(value) = object.get(key).and_then(Value::as_str)
                    && let Some(reason) = output_limit_reason_from_text(value)
                {
                    return Some(reason.to_owned());
                }
            }
            None
        }
        Value::String(text) if !text.trim().is_empty() => Some(
            output_limit_reason_from_text(text)
                .map(str::to_owned)
                .unwrap_or_else(|| text.trim().to_ascii_lowercase()),
        ),
        _ => None,
    }
}

pub(super) fn incomplete_terminal_reason(value: &Value) -> String {
    let response = &value["response"];
    for candidate in [
        &response["incomplete_details"],
        &response["error"],
        &value["incomplete_details"],
        &value["error"],
    ] {
        if let Some(reason) = reason_from_candidate(candidate) {
            return reason;
        }
    }
    String::new()
}

pub(super) fn output_token_budget(body: &Value) -> Option<u64> {
    for key in ["max_output_tokens", "max_completion_tokens", "max_tokens"] {
        if let Some(value) = body.get(key)
            && let Some(number) = value.as_f64()
            && number.is_finite()
            && number > 0.0
        {
            return Some(number.trunc() as u64);
        }
    }
    None
}

pub(super) fn reported_output_tokens(value: &Value) -> Option<i64> {
    let usage = value["response"]["usage"]
        .as_object()
        .or_else(|| value["usage"].as_object())?;
    for key in ["output_tokens", "completion_tokens"] {
        if let Some(number) = usage.get(key).and_then(Value::as_f64)
            && number.is_finite()
        {
            return Some(number.trunc() as i64);
        }
    }
    None
}

pub(super) fn stopped_below_client_budget(value: &Value, budget: Option<u64>) -> bool {
    let Some(budget) = budget else {
        return false;
    };
    let Some(output_tokens) = reported_output_tokens(value) else {
        return false;
    };
    output_tokens > 0
        && output_tokens < i64::try_from(budget.saturating_sub(128).max(1)).unwrap_or(i64::MAX)
}

pub(super) fn has_visible_text(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.chars()
            .any(|character| character != '​' && !character.is_whitespace())
    })
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

pub(super) fn payload_has_tool_activity(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(payload_has_tool_activity),
        Value::Object(object) => {
            if let Some(kind) = object.get("type").and_then(Value::as_str)
                && (kind.ends_with("_call")
                    || matches!(kind, "function_call" | "tool_call" | "custom_tool_call"))
            {
                return true;
            }
            if object
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty())
            {
                return true;
            }
            if object.get("function_call").is_some_and(python_truthy) {
                return true;
            }
            if object
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
                && (object.contains_key("arguments") || object.contains_key("call_id"))
            {
                return true;
            }
            object.values().any(payload_has_tool_activity)
        }
        _ => false,
    }
}

fn collect_response_text(value: &Value, chunks: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_response_text(item, chunks);
            }
        }
        Value::Object(object) => {
            for key in ["output_text", "text", "content", "delta"] {
                if let Some(Value::String(text)) = object.get(key) {
                    chunks.push(text.clone());
                }
            }
            for nested in object.values() {
                collect_response_text(nested, chunks);
            }
        }
        _ => {}
    }
}

fn text_contains_visible(value: &Value) -> bool {
    let mut chunks = Vec::new();
    collect_response_text(value, &mut chunks);
    chunks
        .iter()
        .any(|chunk| has_visible_text(&Value::String(chunk.clone())))
}

pub(super) fn output_item_has_assistant_text(item: &Value) -> bool {
    if !item.is_object() {
        return false;
    }
    let kind = item["type"].as_str().unwrap_or_default();
    if kind == "reasoning" || is_tool_call(item) {
        return false;
    }
    text_contains_visible(item)
}

pub(super) fn response_carries_client_output(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(response_carries_client_output),
        Value::Object(object) => {
            for key in ["response", "item", "message"] {
                if let Some(nested) = object.get(key)
                    && (nested.is_object() || nested.is_array())
                {
                    return response_carries_client_output(nested);
                }
            }
            if payload_has_tool_activity(value) {
                return true;
            }
            if object.get("output_text").is_some_and(has_visible_text) {
                return true;
            }
            if object
                .get("output")
                .and_then(Value::as_array)
                .is_some_and(|output| {
                    output
                        .iter()
                        .any(|item| item.is_object() && output_item_has_assistant_text(item))
                })
            {
                return true;
            }
            match object.get("type").and_then(Value::as_str) {
                Some("output_text") => object.get("text").is_some_and(has_visible_text),
                Some("message") => output_item_has_assistant_text(value),
                _ => false,
            }
        }
        _ => false,
    }
}

pub(super) fn complete_incomplete_statuses(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if object.get("status").and_then(Value::as_str) == Some("incomplete") {
                object.insert("status".into(), Value::String("completed".into()));
            }
            for nested in object.values_mut() {
                complete_incomplete_statuses(nested);
            }
        }
        Value::Array(items) => {
            for item in items {
                complete_incomplete_statuses(item);
            }
        }
        _ => {}
    }
}

fn json_index(value: &Value) -> Option<i64> {
    let number = value.as_number()?;
    number
        .as_i64()
        .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok()))
}

fn item_key(item: &Value) -> Option<String> {
    for key in ["id", "call_id"] {
        if let Some(value) = item[key].as_str().filter(|value| !value.is_empty()) {
            return Some(value.to_owned());
        }
    }
    None
}

fn identity_keys(item: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) {
        keys.push(id.to_owned());
    }
    if is_tool_call(item)
        && let Some(id) = item["call_id"].as_str().filter(|id| !id.is_empty())
        && !keys.iter().any(|key| key == id)
    {
        keys.push(id.to_owned());
    }
    keys
}

fn normalized_function_arguments(value: &Value) -> Option<String> {
    match value {
        Value::Object(_) => serde_json::to_string(value).ok(),
        Value::String(text) if text.trim().is_empty() => Some("{}".into()),
        Value::String(text) => {
            let parsed = serde_json::from_str::<Value>(text.trim()).ok()?;
            parsed
                .is_object()
                .then(|| serde_json::to_string(&parsed).ok())
                .flatten()
        }
        Value::Null => Some("{}".into()),
        _ => None,
    }
}

fn merge_objects(base: Value, overlay: Value) -> Value {
    match (base, overlay) {
        (Value::Object(mut base), Value::Object(overlay)) => {
            base.extend(overlay);
            Value::Object(base)
        }
        (_, overlay) => overlay,
    }
}

fn apply_stream_arguments(
    mut item: Value,
    arguments: &HashMap<String, String>,
    aliases: &HashMap<String, HashSet<String>>,
) -> Value {
    if item["type"] != "function_call" {
        return item;
    }
    let mut keys = identity_keys(&item);
    for key in identity_keys(&item) {
        if let Some(alias) = aliases.get(&key) {
            let mut sorted: Vec<_> = alias.iter().cloned().collect();
            sorted.sort();
            for key in sorted {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
    }
    let Some(value) = keys.iter().find_map(|key| arguments.get(key)) else {
        return item;
    };
    if let Some(normalized) = normalized_function_arguments(&Value::String(value.clone()))
        && item["arguments"].as_str() != Some(normalized.as_str())
    {
        item["arguments"] = Value::String(normalized);
    }
    item
}

fn assistant_message(item: &Value) -> bool {
    item["type"] == "message"
        && item["role"]
            .as_str()
            .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
}

pub(super) fn commentary_only(output: &[Value]) -> bool {
    let mut progress = false;
    for item in output {
        if is_tool_call(item) {
            return false;
        }
        if assistant_message(item) {
            if !item["phase"]
                .as_str()
                .is_some_and(|phase| phase.eq_ignore_ascii_case("commentary"))
            {
                return false;
            }
            progress = true;
        }
    }
    progress
}

fn client_completed_tool(item: &Value) -> bool {
    if item["status"].as_str() != Some("completed") {
        return false;
    }
    match item["type"].as_str() {
        Some("function_call" | "custom_tool_call" | "computer_call") => true,
        Some("tool_search_call") => {
            item["execution"].as_str() == Some("client")
                && item["call_id"].as_str().is_some_and(|id| !id.is_empty())
        }
        _ => false,
    }
}

#[derive(Default)]
pub(super) struct CompletionState {
    created_response: Option<Value>,
    output_by_index: BTreeMap<i64, Value>,
    pending_by_index: BTreeMap<i64, Value>,
    pending_tool_items: HashMap<String, (i64, Value)>,
    interrupted_tool_ids: HashSet<String>,
    last_output_index: Option<i64>,
    seen_output_item_ids: HashSet<String>,
    completed_custom_tool_input_item_ids: HashSet<String>,
    arguments_by_item_id: HashMap<String, String>,
    argument_parts_by_item_id: HashMap<String, Vec<String>>,
    finished_argument_item_ids: HashSet<String>,
    identity_aliases: HashMap<String, HashSet<String>>,
    synthetic_text: String,
    synthetic_done_text: Option<String>,
    model: String,
    response_terminal_seen: bool,
    image_generation_activity: bool,
}

impl CompletionState {
    pub(super) fn new(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            ..Self::default()
        }
    }

    pub(super) fn remember(&mut self, value: &Value) {
        if is_completed_event(value) || is_incomplete_terminal(value) {
            self.response_terminal_seen = true;
        }
        if super::image_generation::response_has_image_generation_activity(value) {
            self.image_generation_activity = true;
        }
        let kind = value["type"].as_str().unwrap_or_default();
        if let Some(model) = value["model"].as_str().filter(|model| !model.is_empty()) {
            self.model = model.to_owned();
        }
        match kind {
            "response.created" => {
                if let Some(response) = value["response"].as_object() {
                    self.created_response = Some(Value::Object(response.clone()));
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                self.remember_output_item(value, kind);
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                self.remember_function_arguments(value, kind);
            }
            _ => {}
        }
        if kind == "response.custom_tool_call_input.done" {
            let id = value["item_id"]
                .as_str()
                .or_else(|| value["id"].as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            if let (Some(id), Some(input)) = (id, value["input"].as_str()) {
                self.completed_custom_tool_input_item_ids.insert(id.clone());
                for (_, item) in self.pending_tool_items.values_mut() {
                    if identity_keys(item).iter().any(|key| key == &id) {
                        item["input"] = input.into();
                    }
                }
            }
        }
        match kind {
            "response.output_text.delta" => {
                if let Some(text) = value["delta"].as_str().filter(|text| !text.is_empty()) {
                    self.synthetic_text.push_str(text);
                    if self.synthetic_text.chars().count() > 8192 {
                        let skip = self.synthetic_text.chars().count() - 8192;
                        let byte = self
                            .synthetic_text
                            .char_indices()
                            .nth(skip)
                            .map(|(index, _)| index)
                            .unwrap_or(0);
                        self.synthetic_text.drain(..byte);
                    }
                }
            }
            "response.output_text.done" => {
                if let Some(text) = value["text"].as_str().filter(|text| !text.is_empty()) {
                    self.synthetic_done_text = Some(text.to_owned());
                }
            }
            _ => {}
        }
    }

    fn output_index_for(&self, value: &Value) -> i64 {
        json_index(&value["output_index"]).unwrap_or(
            i64::try_from(self.output_by_index.len() + self.pending_by_index.len())
                .unwrap_or(i64::MAX),
        )
    }

    fn item_was_interrupted(&self, item: &Value) -> bool {
        identity_keys(item)
            .iter()
            .any(|key| self.interrupted_tool_ids.contains(key))
    }

    fn has_pending_unfinished_client_call(&self) -> bool {
        self.pending_tool_items.iter().any(|(key, (_, item))| {
            matches!(
                item["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            ) && !self.completed_custom_tool_input_item_ids.contains(key)
                && !self.finished_argument_item_ids.contains(key)
        })
    }

    pub(super) fn suppress_unfinished_client_call(&mut self, item: &Value) {
        let mut keys = identity_keys(item);
        if let Some(key) = self.pending_tool_key_for_item(item)
            && let Some((_, pending)) = self.pending_tool_items.remove(&key)
        {
            for pending_key in identity_keys(&pending) {
                if !keys.contains(&pending_key) {
                    keys.push(pending_key);
                }
            }
        }
        self.interrupted_tool_ids.extend(keys);
    }

    fn codex_tool_output_limit(&self, terminal: &Value, codex: bool, budget: Option<u64>) -> bool {
        if !codex || terminal["type"].as_str() != Some("response.incomplete") {
            return false;
        }
        let Some(response) = terminal["response"].as_object() else {
            return false;
        };
        if response.get("error").is_some_and(python_truthy) {
            return false;
        }
        let unfinished_call = !self.interrupted_tool_ids.is_empty()
            || self.has_pending_unfinished_client_call()
            || response
                .get("output")
                .and_then(Value::as_array)
                .is_some_and(|output| output.iter().any(is_unfinished_client_call));
        is_output_limit_reason(&incomplete_terminal_reason(terminal))
            && !stopped_below_client_budget(terminal, budget)
            && unfinished_call
    }

    fn remember_identity_aliases(&mut self, keys: &[String]) -> Vec<String> {
        let mut group: HashSet<String> =
            keys.iter().filter(|key| !key.is_empty()).cloned().collect();
        for key in keys {
            if let Some(aliases) = self.identity_aliases.get(key) {
                group.extend(aliases.iter().cloned());
            }
        }
        for key in &group {
            self.identity_aliases.insert(key.clone(), group.clone());
        }
        let mut ordered = keys.to_vec();
        let mut extra: Vec<_> = group
            .into_iter()
            .filter(|key| !ordered.contains(key))
            .collect();
        extra.sort();
        ordered.extend(extra);
        ordered
    }

    fn identity_keys_for_item(&mut self, item: &Value, fallback: &str) -> Vec<String> {
        let mut declared = identity_keys(item);
        if declared.is_empty() {
            declared.push(fallback.to_owned());
        } else if !declared.iter().any(|key| key == fallback) {
            declared.insert(0, fallback.to_owned());
        }
        self.remember_identity_aliases(&declared)
    }

    fn remember_output_item(&mut self, value: &Value, kind: &str) {
        let Some(raw_item) = value["item"].as_object() else {
            return;
        };
        let mut item = Value::Object(raw_item.clone());
        let index = self.output_index_for(value);
        self.last_output_index = Some(self.last_output_index.map_or(index, |last| last.max(index)));
        if kind == "response.output_item.done"
            && let Some(pending) = self.pending_by_index.remove(&index)
        {
            item = merge_objects(pending, item);
        }
        if let Some(item_id) = item_key(&item)
            && item["type"] == "function_call"
        {
            let keys = self.identity_keys_for_item(&item, &item_id);
            let mut accumulated = keys
                .iter()
                .find_map(|key| self.arguments_by_item_id.get(key).cloned());
            if let Some(parts) = keys
                .iter()
                .find_map(|key| self.argument_parts_by_item_id.get(key))
                && !parts.is_empty()
            {
                accumulated = Some(parts.concat());
            } else if accumulated.is_none() && !self.finished_argument_item_ids.contains(&item_id) {
                let existing = item.get("arguments").or_else(|| item.get("input"));
                if let Some(existing) = existing
                    && existing.as_str().is_some_and(|text| !text.is_empty())
                {
                    accumulated = normalized_function_arguments(existing);
                }
            }
            if let Some(accumulated) = accumulated {
                for key in &keys {
                    self.arguments_by_item_id
                        .insert(key.clone(), accumulated.clone());
                }
            }
        }
        if kind == "response.output_item.done" {
            let item =
                apply_stream_arguments(item, &self.arguments_by_item_id, &self.identity_aliases);
            self.output_by_index.insert(index, item.clone());
            let keys = identity_keys(&item);
            self.seen_output_item_ids.extend(keys.iter().cloned());
            if let Some(key) = self.pending_tool_key_for_item(&item) {
                self.pending_tool_items.remove(&key);
            }
        } else {
            if item["type"] == "function_call" && item["arguments"].is_null() {
                item["arguments"] = Value::String(String::new());
            }
            if is_tool_call(&item)
                && let Some(id) = item_key(&item)
            {
                self.pending_tool_items.insert(id, (index, item.clone()));
            }
            self.pending_by_index.insert(index, item);
        }
    }

    fn expanded_aliases(&self, keys: &[String]) -> Vec<String> {
        let mut expanded = Vec::new();
        for key in keys {
            if !key.is_empty() && !expanded.contains(key) {
                expanded.push(key.clone());
            }
        }
        for key in keys {
            if let Some(aliases) = self.identity_aliases.get(key) {
                let mut sorted: Vec<_> = aliases.iter().cloned().collect();
                sorted.sort();
                for alias in sorted {
                    if !expanded.contains(&alias) {
                        expanded.push(alias);
                    }
                }
            }
        }
        expanded
    }

    fn remember_function_arguments(&mut self, value: &Value, kind: &str) {
        let Some(key) = ["item_id", "call_id", "id"]
            .iter()
            .find_map(|key| {
                value
                    .get(*key)
                    .and_then(Value::as_str)
                    .filter(|key| !key.is_empty())
            })
            .map(str::to_owned)
        else {
            return;
        };
        let mut keys = vec![key];
        for name in ["item_id", "call_id", "id"] {
            if let Some(key) = value[name].as_str().filter(|key| !key.is_empty())
                && !keys.iter().any(|existing| existing == key)
            {
                keys.push(key.to_owned());
            }
        }
        let keys = self.expanded_aliases(&keys);
        if kind.ends_with(".delta") {
            if let Some(delta) = value["delta"].as_str() {
                for key in keys {
                    self.argument_parts_by_item_id
                        .entry(key)
                        .or_default()
                        .push(delta.to_owned());
                }
            }
            return;
        }
        let arguments = value["arguments"].as_str().map(str::to_owned).or_else(|| {
            keys.iter().find_map(|key| {
                self.argument_parts_by_item_id
                    .get(key)
                    .map(|parts| parts.concat())
            })
        });
        if let Some(arguments) = arguments
            && let Some(normalized) = normalized_function_arguments(&Value::String(arguments))
        {
            for key in keys {
                self.arguments_by_item_id
                    .insert(key.clone(), normalized.clone());
                self.finished_argument_item_ids.insert(key);
            }
        }
    }

    fn pending_tool_key_for_item(&self, item: &Value) -> Option<String> {
        for key in identity_keys(item) {
            if self.pending_tool_items.contains_key(&key) {
                return Some(key);
            }
        }
        let call_id = item["call_id"].as_str().filter(|id| !id.is_empty())?;
        self.pending_tool_items
            .iter()
            .find_map(|(key, (_, pending))| {
                (pending["call_id"].as_str() == Some(call_id)).then(|| key.clone())
            })
    }

    fn synthesized_text(&self) -> String {
        if self
            .synthetic_done_text
            .as_deref()
            .is_some_and(|text| has_visible_text(&Value::String(text.to_owned())))
        {
            return self.synthetic_done_text.clone().unwrap_or_default();
        }
        if has_visible_text(&Value::String(self.synthetic_text.clone())) {
            self.synthetic_text.clone()
        } else {
            String::new()
        }
    }

    fn completed_output_items(&self, allow_tool_call_only: bool) -> Option<BTreeMap<i64, Value>> {
        let items = &self.output_by_index;
        if items.is_empty() {
            return Some(BTreeMap::new());
        }
        let visible_answer = items.values().any(|item| {
            item["type"] == "message"
                && item["role"]
                    .as_str()
                    .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
                && output_item_has_assistant_text(item)
        });
        if visible_answer {
            return Some(items.clone());
        }
        if items.values().all(is_tool_call) {
            if allow_tool_call_only {
                return Some(items.clone());
            }
            if has_visible_text(&Value::String(self.synthesized_text())) {
                return Some(BTreeMap::new());
            }
            return None;
        }
        if has_visible_text(&Value::String(self.synthesized_text())) {
            return Some(BTreeMap::new());
        }
        None
    }

    fn synthesized_completed_event(
        &self,
        output_items: &BTreeMap<i64, Value>,
        fallback_text: Option<&str>,
        fallback_phase: Option<&str>,
        end_turn: Option<bool>,
        terminal: &Value,
    ) -> Option<Value> {
        let text = fallback_text.unwrap_or_default();
        if output_items.is_empty() && !has_visible_text(&Value::String(text.to_owned())) {
            return None;
        }
        let mut response = self.created_response.clone().unwrap_or_else(|| json!({}));
        if !response.is_object() {
            response = json!({});
        }
        response["id"] = response["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| "resp_synthesized".to_owned())
            .into();
        response["object"] = "response".into();
        if output_items.is_empty() {
            let elapsed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let mut message = json!({
                "id":format!("msg_synthesized_{}_{}", std::process::id(), elapsed.as_nanos()),
                "type":"message",
                "status":"completed",
                "role":"assistant",
                "content":[{"type":"output_text","text":text,"annotations":[]}]
            });
            if let Some(phase) = fallback_phase {
                message["phase"] = phase.into();
            }
            response["output"] = json!([message]);
            response["output_text"] = text.into();
        } else {
            response["output"] = Value::Array(output_items.values().cloned().collect());
        }
        response["status"] = "completed".into();
        if let Some(end_turn) = end_turn {
            response["end_turn"] = end_turn.into();
        }
        if let Some(usage) = terminal["response"]["usage"].as_object() {
            response["usage"] = Value::Object(usage.clone());
        }
        let mut event = json!({"type":"response.completed","response":response});
        if !self.model.is_empty() {
            event["model"] = self.model.clone().into();
        }
        Some(event)
    }

    fn output_limit_eligible(&self, terminal: &Value, budget: Option<u64>) -> bool {
        is_incomplete_terminal(terminal)
            && is_output_limit_reason(&incomplete_terminal_reason(terminal))
            && !stopped_below_client_budget(terminal, budget)
    }

    pub(super) fn output_limit_direct_completed(
        &self,
        terminal: &Value,
        budget: Option<u64>,
    ) -> Option<Value> {
        if !self.output_limit_eligible(terminal, budget) {
            return None;
        }
        let response = terminal["response"].as_object()?;
        if !response_carries_client_output(&Value::Object(response.clone())) {
            return None;
        }
        let mut completed = terminal.clone();
        completed["type"] = "response.completed".into();
        completed["response"]["status"] = "completed".into();
        if let Some(response) = completed["response"].as_object_mut() {
            response.remove("incomplete_details");
        }
        complete_incomplete_statuses(&mut completed["response"]);
        Some(completed)
    }

    pub(super) fn output_limit_state_completed(
        &self,
        terminal: &Value,
        budget: Option<u64>,
    ) -> Option<Value> {
        if !self.output_limit_eligible(terminal, budget) {
            return None;
        }
        let output_items = self.completed_output_items(true)?;
        let text = self.synthesized_text();
        self.synthesized_completed_event(
            &output_items,
            has_visible_text(&Value::String(text.clone())).then_some(text.as_str()),
            None,
            terminal["response"]["end_turn"].as_bool(),
            terminal,
        )
    }

    pub(super) fn tool_call_only_completed(&self) -> Option<Value> {
        if has_visible_text(&Value::String(self.synthesized_text())) {
            return None;
        }
        let output_items = self.completed_output_items(true)?;
        if output_items.is_empty()
            || output_items.values().any(|item| {
                item["type"] == "message"
                    && item["role"]
                        .as_str()
                        .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
                    && output_item_has_assistant_text(item)
            })
            || !output_items.values().all(is_tool_call)
        {
            return None;
        }
        self.synthesized_completed_event(
            &output_items,
            Some(self.synthesized_text().as_str()),
            None,
            None,
            &Value::Null,
        )
    }

    pub(super) fn image_generation_completion_event(&self) -> Option<Value> {
        if !self.image_generation_activity || self.response_terminal_seen {
            return None;
        }
        let output_items = self.completed_output_items(true)?;
        if output_items.is_empty() {
            return None;
        }
        let payload = Value::Array(output_items.values().cloned().collect());
        if !super::image_generation::response_has_image_generation_result_payload(&payload) {
            return None;
        }
        self.synthesized_completed_event(&output_items, None, None, None, &Value::Null)
    }

    pub(super) fn custom_tool_completion_events(&mut self) -> Vec<Value> {
        if self
            .output_by_index
            .values()
            .any(|item| assistant_message(item) && output_item_has_assistant_text(item))
            || has_visible_text(&Value::String(self.synthesized_text()))
        {
            return Vec::new();
        }
        let completed_custom = self
            .output_by_index
            .values()
            .filter(|item| item["type"] == "custom_tool_call")
            .count();
        if self.pending_tool_items.is_empty() && completed_custom == 0 {
            return Vec::new();
        }
        if self.output_by_index.values().any(|item| {
            !matches!(
                item["type"].as_str(),
                Some("reasoning" | "custom_tool_call")
            )
        }) {
            return Vec::new();
        }
        for (_, item) in self.pending_tool_items.values() {
            if item["type"] != "custom_tool_call"
                || !identity_keys(item)
                    .iter()
                    .any(|key| self.completed_custom_tool_input_item_ids.contains(key))
            {
                return Vec::new();
            }
        }
        let mut output = self.output_by_index.clone();
        let mut prefix = Vec::new();
        if !self.pending_tool_items.is_empty() {
            let mut pending: Vec<_> = self.pending_tool_items.values().cloned().collect();
            pending.sort_by_key(|(index, _)| *index);
            for (index, mut item) in pending {
                item["status"] = "completed".into();
                let mut done =
                    json!({"type":"response.output_item.done","output_index":index,"item":item});
                if !self.model.is_empty() {
                    done["model"] = self.model.clone().into();
                }
                prefix.push(done);
                output.insert(index, item);
            }
            self.pending_tool_items.clear();
        }
        let empty = json!({});
        if let Some(completed) = self.synthesized_completed_event(&output, None, None, None, &empty)
        {
            prefix.push(completed);
        }
        prefix
    }

    pub(super) fn missing_completed_tool_events(&mut self, terminal: &Value) -> Vec<Value> {
        let Some(output) = terminal["response"]["output"].as_array() else {
            return Vec::new();
        };
        let model = terminal["model"].as_str();
        let mut events = Vec::new();
        for (index, item) in output.iter().enumerate() {
            if !is_tool_call(item) {
                continue;
            }
            let keys = identity_keys(item);
            if keys
                .iter()
                .any(|key| self.seen_output_item_ids.contains(key))
            {
                continue;
            }
            let pending = self
                .pending_tool_key_for_item(item)
                .and_then(|key| self.pending_tool_items.remove(&key));
            let mut done_item = item.clone();
            if pending.is_some()
                && !done_item["id"].is_string()
                && let Some(id) = pending.as_ref().and_then(|(_, item)| item["id"].as_str())
            {
                done_item["id"] = id.into();
            }
            let mut added_item = done_item.clone();
            if added_item["status"] == "completed" {
                added_item["status"] = "in_progress".into();
            }
            let mut added = json!({
                "type":"response.output_item.added",
                "output_index":index,
                "item":added_item
            });
            let mut done = json!({
                "type":"response.output_item.done",
                "output_index":index,
                "item":done_item
            });
            if let Some(model) = model {
                done["model"] = model.into();
                if pending.is_none() {
                    added["model"] = model.into();
                }
            }
            if pending.is_none() {
                events.push(added);
            }
            events.push(done);
            self.seen_output_item_ids.extend(keys);
        }
        events
    }

    fn message_item_stream_events(item: &Value, index: i64) -> Vec<Value> {
        let content = item["content"]
            .as_array()
            .and_then(|items| items.first())
            .cloned()
            .unwrap_or_else(|| json!({"type": "output_text", "text": "", "annotations": []}));
        let text = content["text"].as_str().unwrap_or_default();
        let mut added_item = item.clone();
        added_item["status"] = "in_progress".into();
        added_item["content"] = json!([]);
        let mut events = vec![
            json!({
                "type": "response.output_item.added",
                "output_index": index,
                "item": added_item,
            }),
            json!({
                "type": "response.content_part.added",
                "item_id": item.get("id"),
                "output_index": index,
                "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": []},
            }),
        ];
        if !text.is_empty() {
            events.push(json!({
                "type": "response.output_text.delta",
                "item_id": item.get("id"),
                "output_index": index,
                "content_index": 0,
                "delta": text,
            }));
        }
        events.extend([
            json!({
                "type": "response.output_text.done",
                "item_id": item.get("id"),
                "output_index": index,
                "content_index": 0,
                "text": text,
            }),
            json!({
                "type": "response.content_part.done",
                "item_id": item.get("id"),
                "output_index": index,
                "content_index": 0,
                "part": content,
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item,
            }),
        ]);
        events
    }

    pub(super) fn interrupted_tool_step(
        &mut self,
        terminal: &Value,
        codex: bool,
        budget: Option<u64>,
        trailing_progress: usize,
    ) -> Option<ItemCapOutcome> {
        self.codex_tool_output_limit(terminal, codex, budget)
            .then(|| self.committed_incomplete_outcome(terminal, trailing_progress, true))
    }

    pub(super) fn has_completed_call_in_terminal(terminal: &Value) -> bool {
        terminal["response"]["output"]
            .as_array()
            .is_some_and(|output| output.iter().any(client_completed_tool))
    }

    pub(super) fn item_cap_outcome(
        &mut self,
        terminal: &Value,
        trailing_progress: usize,
    ) -> ItemCapOutcome {
        self.committed_incomplete_outcome(terminal, trailing_progress, false)
    }

    fn committed_incomplete_outcome(
        &mut self,
        terminal: &Value,
        trailing_progress: usize,
        tool_cut: bool,
    ) -> ItemCapOutcome {
        let mut completed_items = self.output_by_index.clone();
        if tool_cut {
            completed_items.retain(|_, item| {
                !is_unfinished_client_call(item) && !self.item_was_interrupted(item)
            });
        }
        let terminal_output = terminal["response"]["output"].as_array();
        if let Some(output) = terminal_output {
            for (index, raw_item) in output.iter().enumerate() {
                if !raw_item.is_object() {
                    continue;
                }
                let index = i64::try_from(index).unwrap_or(i64::MAX);
                let mut item = raw_item.clone();
                let mut target_index = index;
                if is_tool_call(&item) {
                    if is_unfinished_client_call(&item) || self.item_was_interrupted(&item) {
                        continue;
                    }
                    let pending_key = self.pending_tool_key_for_item(&item);
                    let arguments_finished = identity_keys(&item)
                        .iter()
                        .any(|key| self.finished_argument_item_ids.contains(key));
                    if item["status"] != "completed"
                        && !(pending_key.is_some() && arguments_finished)
                    {
                        continue;
                    }
                    item["status"] = "completed".into();
                    if let Some(key) = pending_key
                        && let Some((pending_index, pending)) =
                            self.pending_tool_items.get(&key).cloned()
                    {
                        item = merge_objects(pending, item);
                        item["status"] = "completed".into();
                        item = apply_stream_arguments(
                            item,
                            &self.arguments_by_item_id,
                            &self.identity_aliases,
                        );
                        target_index = pending_index;
                    }
                } else if item["status"] != "completed" {
                    item["status"] = "completed".into();
                }
                if assistant_message(&item) {
                    item["phase"] = "commentary".into();
                    item["status"] = "completed".into();
                }
                completed_items.entry(target_index).or_insert(item);
            }
        }
        for item in completed_items.values_mut() {
            if assistant_message(item) {
                item["phase"] = "commentary".into();
                item["status"] = "completed".into();
            } else if item["type"] == "reasoning" {
                item["status"] = "completed".into();
            }
        }
        let has_completed_tool = completed_items.values().any(client_completed_tool);
        let assistant_messages = completed_items
            .values()
            .filter(|item| assistant_message(item) && output_item_has_assistant_text(item))
            .count();
        if trailing_progress >= 2 && (!has_completed_tool || assistant_messages > 0) {
            let model = if self.model.trim().is_empty() {
                "the requested model"
            } else {
                self.model.trim()
            };
            return ItemCapOutcome::Failed(failed_event(
                if model == "the requested model" {
                    ""
                } else {
                    model
                },
                "invalid_request_error",
                "invalid_prompt",
                format!(
                    "{model} continued returning progress-only commentary after the router's recovery checkpoint. The router stopped this turn to prevent an infinite replay; review the current work and start a new turn."
                ),
            ));
        }
        let mut events = Vec::new();
        if !has_completed_tool {
            let progress_text = if assistant_messages > 0 || tool_cut {
                String::new()
            } else {
                self.synthesized_text().trim().to_owned()
            };
            let continuation = if tool_cut {
                TOOL_OUTPUT_LIMIT_CONTINUATION_TEXT
            } else {
                ITEM_CAP_CONTINUATION_TEXT
            };
            let text = [progress_text, continuation.to_owned()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let elapsed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let next_index = self
                .last_output_index
                .unwrap_or(-1)
                .max(completed_items.keys().next_back().copied().unwrap_or(-1))
                .saturating_add(1);
            let continuation_item = json!({
                "id":format!("msg_continue_{}_{}", std::process::id(), elapsed.as_nanos()),
                "type":"message",
                "status":"completed",
                "role":"assistant",
                "phase":"commentary",
                "content":[{"type":"output_text","text":text,"annotations":[]}]
            });
            if tool_cut {
                events.extend(Self::message_item_stream_events(
                    &continuation_item,
                    next_index,
                ));
            }
            completed_items.insert(next_index, continuation_item);
        }
        let fallback = if !has_completed_tool {
            Some(if tool_cut {
                TOOL_OUTPUT_LIMIT_CONTINUATION_TEXT
            } else {
                ITEM_CAP_CONTINUATION_TEXT
            })
        } else {
            None
        };
        let Some(completed) = self.synthesized_completed_event(
            &completed_items,
            fallback,
            Some("commentary"),
            Some(false),
            terminal,
        ) else {
            return ItemCapOutcome::Completed(events);
        };
        if has_completed_tool {
            events = self.missing_completed_tool_events(&completed);
        }
        events.push(completed);
        ItemCapOutcome::Completed(events)
    }

    pub(super) fn upstream_incomplete_failure(&self) -> Value {
        let label = if self.model.trim().is_empty() {
            "the requested model"
        } else {
            self.model.trim()
        };
        failed_event(
            if label == "the requested model" {
                ""
            } else {
                label
            },
            "server_error",
            "upstream_stream_incomplete",
            format!(
                "{label} ended this turn with an incomplete response of its own, so the stream ended without a terminal response event. Send the message again and it will continue on a working route."
            ),
        )
    }
}

pub(super) enum ItemCapOutcome {
    Completed(Vec<Value>),
    Failed(Value),
}

pub(super) fn failed_event(model: &str, error_type: &str, code: &str, message: String) -> Value {
    let model = model.trim();
    let model = if model.is_empty() { "unknown" } else { model };
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let identifier = format!("resp_failed_{}_{}", std::process::id(), elapsed.as_nanos());
    let response = json!({
        "id": identifier,
        "object": "response",
        "created_at": elapsed.as_secs(),
        "model": model,
        "status": "failed",
        "output": [],
        "error": {"type": error_type, "code": code, "message": message},
    });
    json!({"type": "response.failed", "model": model, "response": response})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_current_and_legacy_completed_terminals() {
        assert!(is_completed_event(
            &json!({"type": "response.completed", "response": {}})
        ));
        assert!(is_completed_event(&json!({
            "type": "response",
            "response": {"status": "completed", "output": []}
        })));
        assert!(!is_completed_event(&json!({
            "type": "response",
            "response": {"status": "incomplete", "output": []}
        })));
        assert!(!is_completed_event(&json!({"type": "response.created"})));
    }

    #[test]
    fn output_limit_reason_ignores_context_ceiling_words() {
        assert_eq!(
            output_limit_reason_from_text(
                "stream disconnected before completion: Incomplete response returned, reason: max_output_tokens"
            ),
            Some("max_output_tokens")
        );
        assert_eq!(
            output_limit_reason_from_text("exceeded max_tokens"),
            Some("max_tokens")
        );
        assert_eq!(
            output_limit_reason_from_text("maximum context length is 128000 tokens"),
            None
        );
        assert_eq!(
            output_limit_reason_from_text("context_length_exceeded"),
            None
        );
        assert_eq!(
            output_limit_reason_from_text("max_output_tokens_limit"),
            None
        );
    }

    #[test]
    fn incomplete_reasons_prefer_structured_fields_and_read_error_messages() {
        assert_eq!(
            incomplete_terminal_reason(&json!({
                "type": "response.incomplete",
                "response": {"incomplete_details": {"reason": "max_messages"}}
            })),
            "max_messages"
        );
        assert_eq!(
            incomplete_terminal_reason(&json!({
                "type": "response.failed",
                "response": {"error": {"message": "Incomplete response returned, reason: max_output_tokens"}}
            })),
            "max_output_tokens"
        );
    }

    #[test]
    fn client_output_excludes_reasoning_only_responses() {
        assert!(!response_carries_client_output(&json!({
            "output": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "thinking"}]}
            ]
        })));
        assert!(response_carries_client_output(&json!({
            "output": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello"}]}
            ]
        })));
        assert!(response_carries_client_output(&json!({
            "output": [
                {"type": "function_call", "name": "check", "call_id": "call_1", "arguments": "{}"}
            ]
        })));
    }

    #[test]
    fn budget_floor_matches_the_original_128_token_margin() {
        let low = json!({
            "type": "response.incomplete",
            "response": {
                "incomplete_details": {"reason": "max_output_tokens"},
                "usage": {"output_tokens": 1770}
            }
        });
        assert!(stopped_below_client_budget(&low, Some(393216)));
        assert!(!stopped_below_client_budget(&low, Some(1800)));
        assert!(!stopped_below_client_budget(&low, None));
    }

    #[test]
    fn unfinished_client_call_only_matches_cut_function_and_custom_tools() {
        assert!(is_unfinished_client_call(&json!({
            "type":"function_call","status":"incomplete"
        })));
        assert!(is_unfinished_client_call(&json!({
            "type":"custom_tool_call","status":"in_progress"
        })));
        assert!(!is_unfinished_client_call(&json!({
            "type":"function_call","status":"completed"
        })));
        assert!(!is_unfinished_client_call(&json!({
            "type":"computer_call","status":"incomplete"
        })));
    }

    #[test]
    fn codex_tool_output_limit_requires_a_codex_cut_call_and_available_budget() {
        let terminal = json!({
            "type":"response.incomplete",
            "response":{
                "incomplete_details":{"reason":"max_output_tokens"},
                "usage":{"output_tokens":128},
                "output":[{
                    "type":"function_call","id":"fc_cut","call_id":"call_cut",
                    "name":"check","arguments":"{}","status":"incomplete"
                }]
            }
        });
        let state = CompletionState::new("Probe");
        assert!(state.codex_tool_output_limit(&terminal, true, Some(128)));
        assert!(state.codex_tool_output_limit(&terminal, true, None));
        assert!(!state.codex_tool_output_limit(&terminal, false, Some(128)));
        let low_usage = json!({
            "type":"response.incomplete",
            "response":{
                "incomplete_details":{"reason":"max_output_tokens"},
                "usage":{"output_tokens":50},
                "output":[{
                    "type":"function_call","id":"fc_cut","call_id":"call_cut",
                    "name":"check","arguments":"{}","status":"incomplete"
                }]
            }
        });
        assert!(!state.codex_tool_output_limit(&low_usage, true, Some(512)));

        let partial_args = json!({
            "type":"response.incomplete",
            "response":{
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[{
                    "type":"function_call","id":"fc_cut","call_id":"call_cut",
                    "name":"check","arguments":"{","status":"incomplete"
                }]
            }
        });
        assert!(state.codex_tool_output_limit(&partial_args, true, None));

        let no_call = json!({
            "type":"response.incomplete",
            "response":{
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[{"type":"reasoning","status":"incomplete"}]
            }
        });
        assert!(!state.codex_tool_output_limit(&no_call, true, None));
    }

    #[test]
    fn interrupted_tool_continuation_uses_the_highest_observed_output_index() {
        let mut state = CompletionState::new("Probe");
        state.remember(&json!({
            "type":"response.output_item.added","output_index":1,
            "item":{
                "id":"fc_cut","call_id":"call_cut","type":"function_call",
                "name":"read","arguments":"","status":"in_progress"
            }
        }));
        let terminal = json!({
            "type":"response.incomplete",
            "response":{
                "id":"resp_index","status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[]
            }
        });
        let ItemCapOutcome::Completed(events) = state
            .interrupted_tool_step(&terminal, true, None, 0)
            .expect("expected a tool-cut outcome")
        else {
            panic!("expected a completed continuation step");
        };
        let done = events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .expect("expected streamed continuation done");
        assert_eq!(done["output_index"], 2);
        assert_eq!(
            events.last().unwrap()["response"]["output"],
            json!([done["item"]])
        );
    }
}
