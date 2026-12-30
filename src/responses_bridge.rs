//! Responses-to-Chat compatibility for the wire translator.
//!
//! A Responses request carries several tool declarations and history item
//! types that a Chat Completions endpoint cannot accept: Hosted web search,
//! deferred tool search, namespaced client tools, tool-search results and
//! additional_tools.  The original proxy rewrites those before its Responses
//! to Chat bridge.  Keep that normalization here so the actual wire translator
//! can use the same inputs on every route, including protocol fallback.

use axum::{
    body::Body,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    time::{SystemTime, UNIX_EPOCH},
};

const PROVIDER_NATIVE_WEB_SEARCH_TYPES: [&str; 3] = [
    "openrouter:web_search",
    "openrouter.web_search",
    "openrouter_web_search",
];
const HOSTED_WEB_SEARCH_TYPES: [&str; 2] = ["web_search", "web_search_preview"];

const RESPONSES_BRIDGE_NAMESPACE_KEY: &str = "x-young-router-responses-namespace";
const CHAT_BRIDGE_INPUT_SANITIZED_METADATA_KEY: &str = "responses_chat_bridge_input_sanitized";
const TOOL_ADAPTER_INPUT_SANITIZED_METADATA_KEY: &str = "responses_tool_adapter_input_sanitized";

/// Inspect cache strategy only at protocol-owned locations, never inside a
/// schema, tool arguments or business metadata. Callers select request wrappers.
pub(crate) fn has_cache_breakpoints(body: &Value) -> bool {
    fn marked(value: &Value) -> bool {
        !value["cache_control"].is_null() || !value["prompt_cache_breakpoint"].is_null()
    }
    fn content_marked(content: &Value) -> bool {
        let block_marked = |block: &Value| {
            marked(block)
                || declaration_tools_marked(block)
                || (block["type"] == "tool_result" && content_marked(&block["content"]))
        };
        match content {
            Value::Array(parts) => parts.iter().any(block_marked),
            Value::Object(_) => block_marked(content),
            _ => false,
        }
    }
    fn declaration_tools_marked(item: &Value) -> bool {
        matches!(
            item["type"].as_str(),
            Some("additional_tools" | "tool_search_output")
        ) && item["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(tool_marked))
    }
    fn tool_marked(tool: &Value) -> bool {
        marked(tool)
            || marked(&tool["function"])
            || (tool["type"] == "namespace"
                && tool["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(tool_marked)))
    }
    marked(body)
        || content_marked(&body["system"])
        || content_marked(&body["instructions"])
        || body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(tool_marked))
        || body["functions"]
            .as_array()
            .is_some_and(|functions| functions.iter().any(marked))
        || ["messages", "input"].iter().any(|key| {
            body[*key].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    marked(item)
                        || content_marked(&item["content"])
                        || item["tool_calls"]
                            .as_array()
                            .is_some_and(|calls| calls.iter().any(marked))
                        || declaration_tools_marked(item)
                })
            })
        })
}

fn one_shot_claude_subagent(body: &Value, agent: Option<&str>) -> bool {
    if !agent.is_some_and(|ua| ua.starts_with("claude-cli/") || ua.starts_with("claude-code/"))
        || python_truthy(&body["tools"])
        || !body["messages"]
            .as_array()
            .is_some_and(|m| m.len() == 1 && m[0]["role"] == "user")
    {
        return false;
    }
    let mut found = false;
    let mut billing_only = |text: &str| {
        let Some(line) = text.trim().strip_prefix("x-anthropic-billing-header:") else {
            return false;
        };
        if line.contains(['\r', '\n']) {
            return false;
        }
        let mut fields = line
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .peekable();
        fields.peek().is_some()
            && fields.all(|item| {
                let Some((name, value)) = item.split_once('=') else {
                    return false;
                };
                if name.trim() == "cc_is_subagent" {
                    if found || value.trim() != "true" {
                        return false;
                    }
                    found = true;
                }
                !name.trim().is_empty() && !value.trim().is_empty()
            })
    };
    let valid = match &body["system"] {
        Value::String(s) => billing_only(s),
        Value::Array(blocks) => blocks.iter().all(|b| {
            b["type"] == "text"
                && b["text"]
                    .as_str()
                    .is_some_and(|text| text.trim().is_empty() || billing_only(text))
        }),
        _ => false,
    };
    valid && found
}

/// Default Claude breakpoints share the provider's four slots with the client.
/// An explicit client strategy takes precedence, including tool-only marks.
pub(crate) fn mark_anthropic_cache_prefix(body: &mut Value, agent: Option<&str>) {
    if [
        &*body,
        &body["extra_body"],
        &body["litellm_params"],
        &body["litellm_params"]["extra_body"],
    ]
    .into_iter()
    .any(has_cache_breakpoints)
        || one_shot_claude_subagent(body, agent)
    {
        return;
    }
    fn blocks(content: &mut Value, mark: bool) {
        if content.is_string() {
            let text = content.take();
            *content = json!([{"type":"text","text":text}]);
        }
        if mark
            && let Some(block) = content.as_array_mut().and_then(|items| {
                items.iter_mut().rev().find(|b| {
                    b.is_object()
                        && !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking"))
                })
            })
        {
            block["cache_control"] = json!({"type":"ephemeral"});
        }
    }
    if let Some(system) = body.get_mut("system") {
        blocks(system, true);
    }
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        let len = messages.len();
        for (i, message) in messages.iter_mut().enumerate() {
            if let Some(content) = message.get_mut("content") {
                blocks(content, i + 1 == len);
            }
        }
    }
}

#[derive(Debug, Default)]
struct BridgeInputStats {
    dropped_tool_search: usize,
    dropped_additional_tools: usize,
    converted_custom_tool_calls: usize,
    converted_custom_tool_outputs: usize,
    flattened_namespace_calls: usize,
    dropped_blank_assistant_messages: usize,
    lifted_delegation_tasks: usize,
    bridged_agent_messages: usize,
    dropped_agent_messages: usize,
    dropped_agent_message_parts: usize,
    lifted_tool_output_images: usize,
    moved_tool_record_barriers: usize,
}

impl BridgeInputStats {
    fn changed(&self) -> bool {
        self.dropped_tool_search > 0
            || self.dropped_additional_tools > 0
            || self.dropped_blank_assistant_messages > 0
            || self.converted_custom_tool_calls > 0
            || self.converted_custom_tool_outputs > 0
            || self.flattened_namespace_calls > 0
            || self.lifted_delegation_tasks > 0
            || self.lifted_tool_output_images > 0
            || self.bridged_agent_messages > 0
            || self.dropped_agent_messages > 0
            || self.moved_tool_record_barriers > 0
    }

    fn to_value(&self) -> Value {
        if !self.changed() {
            return json!({"changed": false, "dropped_tool_search_items": 0});
        }
        let mut stats = Map::new();
        stats.insert("changed".into(), Value::Bool(true));
        stats.insert(
            "dropped_tool_search_items".into(),
            self.dropped_tool_search.into(),
        );
        if self.lifted_delegation_tasks > 0 {
            stats.insert(
                "lifted_delegation_tasks".into(),
                self.lifted_delegation_tasks.into(),
            );
        }
        if self.lifted_tool_output_images > 0 {
            stats.insert(
                "lifted_tool_output_images".into(),
                self.lifted_tool_output_images.into(),
            );
        }
        if self.bridged_agent_messages > 0 {
            stats.insert(
                "bridged_agent_messages".into(),
                self.bridged_agent_messages.into(),
            );
        }
        if self.dropped_agent_messages > 0 {
            stats.insert(
                "dropped_agent_messages".into(),
                self.dropped_agent_messages.into(),
            );
        }
        if self.dropped_agent_message_parts > 0 {
            stats.insert(
                "dropped_agent_message_encrypted_parts".into(),
                self.dropped_agent_message_parts.into(),
            );
        }
        if self.dropped_additional_tools > 0 {
            stats.insert(
                "dropped_additional_tools_items".into(),
                self.dropped_additional_tools.into(),
            );
        }
        if self.dropped_blank_assistant_messages > 0 {
            stats.insert(
                "dropped_blank_assistant_messages".into(),
                self.dropped_blank_assistant_messages.into(),
            );
        }
        if self.converted_custom_tool_calls > 0 {
            stats.insert(
                "converted_custom_tool_calls".into(),
                self.converted_custom_tool_calls.into(),
            );
        }
        if self.converted_custom_tool_outputs > 0 {
            stats.insert(
                "converted_custom_tool_outputs".into(),
                self.converted_custom_tool_outputs.into(),
            );
        }
        if self.flattened_namespace_calls > 0 {
            stats.insert(
                "flattened_namespace_calls".into(),
                self.flattened_namespace_calls.into(),
            );
        }
        if self.moved_tool_record_barriers > 0 {
            stats.insert(
                "moved_tool_record_barriers".into(),
                self.moved_tool_record_barriers.into(),
            );
        }
        Value::Object(stats)
    }
}

fn set_bridge_input_stats(object: &mut Map<String, Value>, key: &str, stats: &BridgeInputStats) {
    if !stats.changed() {
        return;
    }
    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert(key.to_owned(), stats.to_value());
    object.insert("litellm_metadata".into(), Value::Object(metadata));
}

fn sync_bridge_extra_body_tools(object: &mut Map<String, Value>, tools: &[Value]) {
    let Some(extra) = object.get_mut("extra_body").and_then(Value::as_object_mut) else {
        return;
    };
    if !extra.contains_key("tools") {
        return;
    }
    if tools.is_empty() {
        extra.remove("tools");
    } else {
        extra.insert("tools".into(), Value::Array(tools.to_vec()));
    }
}

const ORIGINAL_MODEL_GROUP_METADATA_KEY: &str = "responses_chat_bridge_original_model_group";

fn metadata_model_group(body: &Value) -> Option<&str> {
    for key in ["litellm_metadata", "metadata"] {
        let Some(metadata) = body.get(key).and_then(Value::as_object) else {
            continue;
        };
        for field in [
            ORIGINAL_MODEL_GROUP_METADATA_KEY,
            "original_model_group",
            "model_group",
        ] {
            if let Some(value) = metadata
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Some(value);
            }
        }
    }
    None
}

fn original_group_from(source: &Value) -> Option<String> {
    metadata_model_group(source).map(str::to_owned).or_else(|| {
        source
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// Port of `_remember_responses_chat_bridge_model_group`: remember the logical
/// group from `source` onto `body` before `wire::translate` overwrites `model`
/// with the upstream model id.
pub(crate) fn remember_bridge_model_group_from(body: &mut Value, source: &Value) {
    let group = original_group_from(source);
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get(ORIGINAL_MODEL_GROUP_METADATA_KEY))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return;
    }
    let Some(group) = group else {
        return;
    };
    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert(ORIGINAL_MODEL_GROUP_METADATA_KEY.into(), group.into());
    object.insert("litellm_metadata".into(), Value::Object(metadata));
}

const PROVIDER_NATIVE_WEB_SEARCH_TYPES_FOR_OPTIONS: [&str; 3] = [
    "openrouter:web_search",
    "openrouter.web_search",
    "openrouter_web_search",
];

fn current_upstream_surface(body: &Value) -> String {
    const KEY: &str = "_young_router_upstream_url_surface";
    let valid = |value: &Value| -> String {
        let text = value.as_str().unwrap_or("").trim().to_ascii_lowercase();
        if matches!(
            text.as_str(),
            "openai/responses" | "openai/chat" | "anthropic"
        ) {
            text
        } else {
            String::new()
        }
    };
    let direct = body.get(KEY).map(valid).unwrap_or_default();
    if !direct.is_empty() {
        return direct;
    }
    for container in ["litellm_metadata", "metadata"] {
        if let Some(value) = body.get(container).and_then(|m| m.get(KEY)) {
            let normalized = valid(value);
            if !normalized.is_empty() {
                return normalized;
            }
        }
    }
    String::new()
}

fn tool_definition_name(tool: &Value) -> Option<&str> {
    tool.get("function")
        .and_then(Value::as_object)
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .or_else(|| tool.get("name").and_then(Value::as_str))
        .filter(|name| !name.trim().is_empty())
}

fn tool_is_web_search_declaration(tool: &Value) -> bool {
    let Some(object) = tool.as_object() else {
        return false;
    };
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "web_search" | "web_search_preview")
        || PROVIDER_NATIVE_WEB_SEARCH_TYPES_FOR_OPTIONS.contains(&kind)
    {
        return true;
    }
    tool_definition_name(tool).is_some_and(|name| matches!(name, "web_search" | "fetch_content"))
}

fn tool_declares_web_search(tool: &Value) -> bool {
    let Some(object) = tool.as_object() else {
        return false;
    };
    if object.get("type").and_then(Value::as_str) == Some("namespace")
        && object
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("web"))
    {
        return true;
    }
    tool_is_web_search_declaration(tool)
}

fn request_asked_for_web_search(body: &Value) -> bool {
    if body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        matches!(kind, "web_search" | "web_search_preview")
                            || PROVIDER_NATIVE_WEB_SEARCH_TYPES_FOR_OPTIONS.contains(&kind)
                    })
            })
        })
    {
        return true;
    }
    if body.get("web_search_options").is_some()
        || body
            .as_object()
            .is_some_and(|o| o.contains_key("web_search_options"))
    {
        return true;
    }
    let mut declared = Vec::new();
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if tool.is_object() {
                declared.push(tool.clone());
            }
        }
    }
    if let Some(input) = body.get("input").and_then(Value::as_array) {
        declared.extend(additional_tools(&Value::Array(input.clone())));
        declared.extend(tool_search_output_tools(&Value::Array(input.clone())));
    }
    declared.iter().any(tool_declares_web_search)
}

fn collect_bridge_tool_names(tools: &Value, names: &mut HashSet<String>) {
    let Some(items) = tools.as_array() else {
        return;
    };
    for tool in items {
        let Some(object) = tool.as_object() else {
            continue;
        };
        if object.get("type").and_then(Value::as_str) == Some("namespace") {
            collect_bridge_tool_names(object.get("tools").unwrap_or(&Value::Null), names);
            continue;
        }
        let name = object
            .get("function")
            .and_then(Value::as_object)
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .or_else(|| object.get("name").and_then(Value::as_str));
        if let Some(name) = valid_chat_tool_name(name) {
            names.insert(name.to_owned());
        }
    }
}

fn bridge_sends_tool_named(body: &Value, name: &str) -> bool {
    let mut names = HashSet::new();
    collect_bridge_tool_names(body.get("tools").unwrap_or(&Value::Null), &mut names);
    let additional = additional_tools(body.get("input").unwrap_or(&Value::Null));
    collect_bridge_tool_names(&Value::Array(additional), &mut names);
    names.contains(name)
}

#[cfg(test)]
fn insert_bridge_metadata_flag(body: &mut Value, key: &str, value: Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if !object.get("litellm_metadata").is_some_and(Value::is_object) {
        object.insert("litellm_metadata".into(), json!({}));
    }
    if let Some(metadata) = object
        .get_mut("litellm_metadata")
        .and_then(Value::as_object_mut)
    {
        metadata.insert(key.to_owned(), value);
    }
}

/// Port of `_with_responses_chat_bridge_provider_search`.  Declares the
/// provider's own Anthropic server-side search as `web_search_options` on a
/// bridge that cannot carry a hosted `web_search` tool.  When the caller's
/// own tools already occupy the `web_search` name, stays silent and records
/// `web_search_provider_declined` so the refusal is traceable.
#[cfg(test)]
pub(crate) fn with_responses_chat_bridge_provider_search(body: &mut Value) {
    let (options, flag) = compute_provider_search(body, None);
    if let Some(options) = options
        && let Some(object) = body.as_object_mut()
    {
        object.insert("web_search_options".into(), options);
    }
    if let Some((key, value)) = flag {
        insert_bridge_metadata_flag(body, key, value);
    }
}

fn compute_provider_search(
    body: &Value,
    declared_source: Option<&Value>,
) -> (Option<Value>, Option<(&'static str, Value)>) {
    if body
        .get("web_search_options")
        .is_some_and(|value| !value.is_null())
    {
        return (None, None);
    }
    if current_upstream_surface(body) != "anthropic" {
        return (None, None);
    }
    let source = declared_source.unwrap_or(body);
    let asked = if declared_source.is_some() {
        let mut merged = body.clone();
        if let (Some(source_object), Some(target_object)) =
            (source.as_object(), merged.as_object_mut())
        {
            for key in ["tools", "input", "web_search_options"] {
                if let Some(value) = source_object.get(key) {
                    target_object.insert(key.to_owned(), value.clone());
                } else {
                    target_object.remove(key);
                }
            }
        }
        request_asked_for_web_search(&merged)
    } else {
        request_asked_for_web_search(body)
    };
    if !asked {
        return (None, None);
    }
    if bridge_sends_tool_named(source, "web_search") {
        return (
            None,
            Some(("web_search_provider_declined", json!("tool_name_taken"))),
        );
    }
    (
        Some(json!({"search_context_size": "medium"})),
        Some(("web_search_provider_declared", json!(true))),
    )
}

/// Convert `web_search_options` into Anthropic's native `web_search_20250305`
/// tool declaration before the body is dispatched to an Anthropic Messages
/// endpoint (LiteLLM's `AnthropicConfig.map_web_search_tool`).  Leaves bodies
/// without `web_search_options` untouched.
pub(crate) fn lift_web_search_options_for_anthropic(body: &Value) -> Option<Value> {
    let options = body.get("web_search_options")?.as_object()?;
    let mut tool = json!({
        "type": "web_search_20250305",
        "name": "web_search"
    });
    if let Some(size) = options.get("search_context_size").and_then(Value::as_str) {
        let max_uses = match size {
            "low" => 1,
            "high" => 10,
            _ => 5,
        };
        tool["max_uses"] = json!(max_uses);
    }
    if let Some(approximate) = options
        .get("user_location")
        .and_then(|value| value.get("approximate"))
        .and_then(Value::as_object)
    {
        let mut location = Map::new();
        for key in ["city", "region", "country", "timezone"] {
            if let Some(value) = approximate.get(key).and_then(Value::as_str) {
                location.insert(key.to_owned(), json!(value));
            }
        }
        if !location.is_empty() {
            location.insert("type".into(), json!("approximate"));
            tool["user_location"] = Value::Object(location);
        }
    }
    let mut updated = body.clone();
    let object = updated.as_object_mut()?;
    object.remove("web_search_options");
    let mut tools = object
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let duplicate = tools.iter().any(|existing| {
        existing.get("name").and_then(Value::as_str) == Some("web_search")
            || existing.get("type").and_then(Value::as_str) == Some("web_search_20250305")
    });
    if !duplicate {
        tools.push(tool);
    }
    object.insert("tools".into(), Value::Array(tools));
    Some(updated)
}

pub(crate) fn prepare_chat_bridge(body: &mut Value) -> bool {
    let source = body.clone();
    let (chat_search_options, chat_search_flag) = compute_provider_search(body, Some(&source));
    remember_bridge_model_group_from(body, &source);
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let input = object.get("input").cloned().unwrap_or(Value::Null);
    let original_tools = object
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let discovered = tool_search_output_tools(&input);
    let additional = additional_tools(&input);
    let discovered_names = tool_search_output_tool_names(&discovered);

    let mut combined = original_tools.clone();
    combined.extend(additional.iter().cloned());
    let had_tools = object.contains_key("tools");
    let (sanitized, sanitize_stats) =
        sanitize_tools_with_stats(&combined, &discovered, &discovered_names, false);

    if sanitize_stats["changed"].as_bool() == Some(true) {
        if !object.get("litellm_metadata").is_some_and(Value::is_object) {
            object.insert("litellm_metadata".into(), json!({}));
        }
        object["litellm_metadata"]["responses_chat_bridge_tool_sanitized"] = sanitize_stats.clone();
    }
    if !additional.is_empty() {
        if !object.get("litellm_metadata").is_some_and(Value::is_object) {
            object.insert("litellm_metadata".into(), json!({}));
        }
        object["litellm_metadata"]["responses_chat_bridge_additional_tools"] = json!({
            "item_count": input
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
                .count(),
            "tool_count": additional.len(),
        });
    }

    let mut search_metadata_written = false;
    if let Some(options) = chat_search_options {
        object.insert("web_search_options".into(), options);
        search_metadata_written = true;
    }
    if let Some((key, value)) = chat_search_flag {
        if !object.get("litellm_metadata").is_some_and(Value::is_object) {
            object.insert("litellm_metadata".into(), json!({}));
        }
        object["litellm_metadata"][key] = value;
        search_metadata_written = true;
    }
    let mut changed = sanitized != original_tools || search_metadata_written;
    if changed || had_tools {
        if sanitized.is_empty() {
            object.remove("tools");
            object.remove("tool_choice");
            object.remove("parallel_tool_calls");
            sync_bridge_extra_body_tools(object, &[]);
        } else {
            object.insert("tools".into(), Value::Array(sanitized.clone()));
            sync_bridge_extra_body_tools(object, &sanitized);
            if let Some(choice) = object.get("tool_choice").cloned() {
                let relaxed = protocol_fallback_relax_tool_choice(object);
                let next = if relaxed {
                    Some(json!("auto"))
                } else {
                    let names = kept_names(&sanitized);
                    sanitize_tool_choice(&choice, &names)
                };
                match next {
                    Some(value) => {
                        object.insert("tool_choice".into(), value);
                    }
                    None => {
                        object.remove("tool_choice");
                    }
                }
                if relaxed {
                    if !object.get("litellm_metadata").is_some_and(Value::is_object) {
                        object.insert("litellm_metadata".into(), json!({}));
                    }
                    object["litellm_metadata"]["responses_chat_bridge_relaxed_forced_tool_choice"] =
                        json!(true);
                }
            }
        }
    }

    let (next_input, input_stats) = bridge_input(&input, &sanitized, &original_tools, true);
    if input_stats.changed() {
        object.insert("input".into(), next_input);
        set_bridge_input_stats(
            object,
            CHAT_BRIDGE_INPUT_SANITIZED_METADATA_KEY,
            &input_stats,
        );
        changed = true;
    }

    if !discovered_names.is_empty() {
        let visible: Vec<&str> = discovered_names
            .iter()
            .filter(|name| !name.is_empty())
            .take(8)
            .map(String::as_str)
            .collect();
        if !visible.is_empty() {
            let note = format!(
                "Responses compatibility note: the previous tool_search result is already available as callable tools in this request: {}. If one of these tools satisfies the user request, call it directly instead of calling tool_search again for the same tool.",
                visible.join(", ")
            );
            match object.get("instructions").and_then(Value::as_str) {
                Some(existing) if !existing.trim().is_empty() => {
                    if !existing.contains(&note) {
                        object.insert(
                            "instructions".into(),
                            format!("{}\n\n{note}", existing.trim_end()).into(),
                        );
                        changed = true;
                    }
                }
                _ => {
                    object.insert("instructions".into(), note.into());
                    changed = true;
                }
            }
        }
    }

    // The Chat bridge maps the Responses output budget to Chat's current
    // max_completion_tokens spelling.  Keeping max_tokens as well would leave
    // two competing controls on the upstream request.
    if let Some(limit) = object.remove("max_output_tokens") {
        if !object.contains_key("max_completion_tokens") {
            object.insert("max_completion_tokens".into(), limit);
        }
        changed = true;
    }
    let mut removed_metadata = false;
    if let Some(extra) = object.get_mut("extra_body").and_then(Value::as_object_mut) {
        removed_metadata = extra.remove("client_metadata").is_some();
        if removed_metadata && extra.is_empty() {
            object.remove("extra_body");
        }
    }
    changed |= removed_metadata;
    changed
}

/// Flatten client tools for a Responses endpoint that accepts ordinary
/// function tools but rejects Codex's namespace/custom/tool_search shapes.
/// Unlike the Chat bridge this stays on the Responses wire and keeps a
/// provider's own Hosted search declaration intact.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponsesToolAdapterMode {
    Preemptive,
    Fallback { native_error: bool },
}

fn protocol_fallback_relax_tool_choice(object: &Map<String, Value>) -> bool {
    const KEY: &str = "_young_router_protocol_fallback_relax_tool_choice";
    object
        .get(KEY)
        .is_some_and(|value| value == &Value::Bool(true))
        || object
            .get("litellm_metadata")
            .and_then(Value::as_object)
            .and_then(|metadata| metadata.get(KEY))
            .is_some_and(|value| value == &Value::Bool(true))
}

fn push_dropped_type(dropped_types: &mut Vec<String>, kind: &str) {
    if !kind.is_empty() && !dropped_types.iter().any(|item| item == kind) {
        dropped_types.push(kind.to_owned());
    }
}

fn schema_has_empty_enum(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(schema_has_empty_enum),
        Value::Object(object) => object.iter().any(|(key, item)| {
            (key == "enum" && item.as_array().is_some_and(Vec::is_empty))
                || schema_has_empty_enum(item)
        }),
        _ => false,
    }
}

fn trace_kept_tool_names(tools: &[Value]) -> Vec<Value> {
    fn visit(tool: &Value, depth: usize, names: &mut Vec<String>) {
        if depth > 2 || names.len() >= 40 {
            return;
        }
        let Some(object) = tool.as_object() else {
            return;
        };
        let name = if object.get("type").and_then(Value::as_str) == Some("function") {
            object
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .or_else(|| {
                    object
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                })
        } else {
            object
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        };
        if let Some(name) = name
            && !names.iter().any(|item| item == name)
            && names.len() < 40
        {
            names.push(name.to_owned());
        }
        for key in ["tools", "functionDeclarations", "function_declarations"] {
            for child in object
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                visit(child, depth + 1, names);
            }
        }
    }
    let mut names = Vec::new();
    for tool in tools {
        visit(tool, 0, &mut names);
        if names.len() >= 40 {
            break;
        }
    }
    names.into_iter().map(Value::String).collect()
}

fn sanitize_tools_with_stats(
    combined: &[Value],
    discovered: &[Value],
    discovered_names: &[String],
    keep_hosted: bool,
) -> (Vec<Value>, Value) {
    let mut sanitized = Vec::new();
    let mut seen = HashSet::new();
    let mut bridged_namespace_tools = 0u64;
    let mut bridged_custom_tools = 0u64;
    let mut bridged_tool_search_tools = 0u64;
    let mut suppressed_tool_search_tools = 0u64;
    let mut invalid_function_tools = 0u64;
    let mut dropped_web_search_tools = 0u64;
    let mut dropped_types: Vec<String> = Vec::new();

    for tool in combined {
        let kind = tool.get("type").and_then(Value::as_str).unwrap_or("");
        let converted = sanitize_tool_for(tool, discovered_names, keep_hosted);
        if kind == "custom" && !converted.is_empty() {
            for value in converted {
                let before = sanitized.len();
                append_unique(&mut sanitized, value, &mut seen);
                if sanitized.len() > before {
                    bridged_custom_tools += 1;
                }
            }
            continue;
        }
        if kind == "tool_search" {
            if discovered_names.is_empty() {
                for value in converted {
                    let before = sanitized.len();
                    append_unique(&mut sanitized, value, &mut seen);
                    if sanitized.len() > before {
                        bridged_tool_search_tools += 1;
                    }
                }
            } else {
                suppressed_tool_search_tools += 1;
                push_dropped_type(&mut dropped_types, kind);
            }
            continue;
        }
        if kind == "namespace" && !converted.is_empty() {
            for value in converted {
                let before = sanitized.len();
                append_unique(&mut sanitized, value, &mut seen);
                if sanitized.len() > before {
                    bridged_namespace_tools += 1;
                }
            }
            continue;
        }
        if PROVIDER_NATIVE_WEB_SEARCH_TYPES.contains(&kind) {
            append_unique(&mut sanitized, tool.clone(), &mut seen);
            continue;
        }
        if HOSTED_WEB_SEARCH_TYPES.contains(&kind) {
            if keep_hosted {
                append_unique(&mut sanitized, tool.clone(), &mut seen);
            } else {
                dropped_web_search_tools += 1;
                push_dropped_type(&mut dropped_types, kind);
            }
            continue;
        }
        if kind == "function" {
            if converted.is_empty() {
                invalid_function_tools += 1;
            } else {
                for value in converted {
                    append_unique(&mut sanitized, value, &mut seen);
                }
            }
            continue;
        }
        if converted.is_empty() {
            push_dropped_type(&mut dropped_types, kind);
        }
        for value in converted {
            append_unique(&mut sanitized, value, &mut seen);
        }
    }

    let mut bridged_tool_search_output_tools = 0u64;
    for tool in discovered {
        for converted in discovered_tool_to_chat(tool) {
            let before = sanitized.len();
            append_unique(&mut sanitized, converted, &mut seen);
            if sanitized.len() > before {
                bridged_tool_search_output_tools += 1;
            }
        }
    }

    let hosted_tool_search_present = sanitized
        .iter()
        .any(|tool| tool.get("type").and_then(Value::as_str) == Some("tool_search"));
    let mut dropped_defer_loading_tools = 0u64;
    if !hosted_tool_search_present {
        for tool in &mut sanitized {
            if let Some(object) = tool.as_object_mut()
                && object.remove("defer_loading").is_some()
            {
                dropped_defer_loading_tools += 1;
            }
        }
    }

    let kept_names_list = trace_kept_tool_names(&sanitized);
    let changed = sanitized != combined
        || combined.iter().any(schema_has_empty_enum)
        || dropped_web_search_tools > 0
        || suppressed_tool_search_tools > 0
        || bridged_tool_search_output_tools > 0
        || dropped_defer_loading_tools > 0;
    let stats = json!({
        "changed": changed,
        "original_count": combined.len(),
        "kept_count": sanitized.len(),
        "dropped_types": dropped_types,
        "invalid_function_tools": invalid_function_tools,
        "bridged_tool_search_tools": bridged_tool_search_tools,
        "suppressed_tool_search_tools": suppressed_tool_search_tools,
        "bridged_namespace_tools": bridged_namespace_tools,
        "bridged_custom_tools": bridged_custom_tools,
        "bridged_tool_search_output_tools": bridged_tool_search_output_tools,
        "dropped_web_search_tools": dropped_web_search_tools,
        "dropped_defer_loading_tools": dropped_defer_loading_tools,
        "tool_search_output_tool_names": discovered_names.iter().take(40).cloned().map(Value::String).collect::<Vec<_>>(),
        "kept_tool_names": kept_names_list,
    });
    (sanitized, stats)
}

#[cfg(test)]
pub(crate) fn prepare_responses_tool_adapter(body: &mut Value) -> bool {
    prepare_responses_tool_adapter_with_mode(
        body,
        ResponsesToolAdapterMode::Fallback {
            native_error: false,
        },
    )
}

pub(crate) fn prepare_responses_tool_adapter_with_mode(
    body: &mut Value,
    mode: ResponsesToolAdapterMode,
) -> bool {
    let (adapter_search_options, adapter_search_flag) = compute_provider_search(body, None);
    let adapter_search_options_written = adapter_search_options.is_some();
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let relax_tool_choice = protocol_fallback_relax_tool_choice(object);
    let input = object.get("input").cloned().unwrap_or(Value::Null);
    let original_tools = object
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let discovered = tool_search_output_tools(&input);
    let additional = additional_tools(&input);
    let additional_items = input
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
        .count();
    let discovered_names = tool_search_output_tool_names(&discovered);
    if !object.contains_key("tools") && discovered.is_empty() && additional.is_empty() {
        return false;
    }
    let mut combined = original_tools.clone();
    combined.extend(additional.iter().cloned());

    let (sanitized, stats) =
        sanitize_tools_with_stats(&combined, &discovered, &discovered_names, true);
    let bridged_namespace_count = stats["bridged_namespace_tools"].as_u64().unwrap_or(0);
    let bridged_custom_count = stats["bridged_custom_tools"].as_u64().unwrap_or(0);
    let stats_changed = stats["changed"].as_bool().unwrap_or(false);

    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert("responses_tool_adapter_attempted".into(), true.into());
    match mode {
        ResponsesToolAdapterMode::Preemptive => {
            metadata.insert("responses_tool_adapter_preemptive".into(), true.into());
            metadata.insert(
                "responses_tool_adapter_preemptive_reason".into(),
                "client_tools_need_responses_tool_adapter".into(),
            );
        }
        ResponsesToolAdapterMode::Fallback { native_error } => {
            metadata.insert(
                "responses_tool_adapter_fallback_reason".into(),
                "native_client_tools_unsupported".into(),
            );
            if native_error {
                metadata.insert(
                    "responses_tool_adapter_native_error_fallback".into(),
                    true.into(),
                );
            }
        }
    }
    if relax_tool_choice {
        metadata.insert(
            "_young_router_protocol_fallback_relax_tool_choice".into(),
            true.into(),
        );
    }
    if stats_changed {
        metadata.insert("responses_tool_adapter_tool_sanitized".into(), stats);
    }
    if !additional.is_empty() {
        metadata.insert(
            "responses_tool_adapter_additional_tools".into(),
            json!({"item_count": additional_items, "tool_count": additional.len()}),
        );
    }

    if let Some(options) = adapter_search_options {
        object.insert("web_search_options".into(), options);
    }
    if let Some((key, value)) = adapter_search_flag {
        metadata.insert(key.to_owned(), value);
    }
    let mut changed = sanitized != original_tools || adapter_search_options_written;
    if sanitized.is_empty() {
        object.remove("tools");
        object.remove("tool_choice");
        object.remove("parallel_tool_calls");
        sync_bridge_extra_body_tools(object, &[]);
    } else {
        object.insert("tools".into(), Value::Array(sanitized.clone()));
        sync_bridge_extra_body_tools(object, &sanitized);
        if bridged_namespace_count > 0 || bridged_custom_count > 0 {
            if !object
                .get("parallel_tool_calls")
                .is_some_and(Value::is_boolean)
            {
                object.insert("parallel_tool_calls".into(), false.into());
                metadata.insert(
                    "responses_tool_adapter_parallel_tool_calls_defaulted".into(),
                    false.into(),
                );
                changed = true;
            }
        }
        let names = kept_names(&sanitized);
        if let Some(choice) = object.get("tool_choice").cloned() {
            let hosted_choice = choice
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "web_search" | "web_search_preview"));
            if relax_tool_choice {
                object.insert("tool_choice".into(), "auto".into());
                metadata.insert(
                    "responses_tool_adapter_relaxed_forced_tool_choice".into(),
                    true.into(),
                );
                changed = true;
            } else if !hosted_choice {
                match sanitize_adapter_tool_choice(&choice, &names) {
                    Some(value) => {
                        changed |= object.get("tool_choice") != Some(&value);
                        object.insert("tool_choice".into(), value);
                    }
                    None => {
                        object.remove("tool_choice");
                    }
                }
            }
        }
    }

    let (next_input, input_stats) = bridge_input(&input, &sanitized, &original_tools, false);
    if input_stats.changed() {
        object.insert("input".into(), next_input);
        metadata.insert(
            TOOL_ADAPTER_INPUT_SANITIZED_METADATA_KEY.into(),
            input_stats.to_value(),
        );
        changed = true;
    }
    if !discovered_names.is_empty() {
        let visible: Vec<&str> = discovered_names
            .iter()
            .filter(|name| !name.is_empty())
            .take(8)
            .map(String::as_str)
            .collect();
        if !visible.is_empty() {
            let note = format!(
                "Responses compatibility note: the previous tool_search result is already available as callable tools in this request: {}. If one of these tools satisfies the user request, call it directly instead of calling tool_search again for the same tool.",
                visible.join(", ")
            );
            match object.get("instructions").and_then(Value::as_str) {
                Some(existing) if !existing.trim().is_empty() => {
                    if !existing.contains(&note) {
                        object.insert(
                            "instructions".into(),
                            format!("{}\n\n{note}", existing.trim_end()).into(),
                        );
                        changed = true;
                    }
                }
                _ => {
                    object.insert("instructions".into(), note.into());
                    changed = true;
                }
            }
        }
    }
    object.insert("litellm_metadata".into(), Value::Object(metadata));
    changed
}

/// The original compaction recovery is tools-only: a signed Codex compaction
/// input must stay byte-exact, so unlike the ordinary adapter this only
/// flattens declarations (and the additional_tools declarations they imply).
pub(crate) fn prepare_responses_compaction_tool_surface(body: &mut Value) -> bool {
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let original_input = object.get("input").cloned().unwrap_or(Value::Null);
    let original_tools = object
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut kept_input = Vec::new();
    let mut lifted_tools = Vec::new();
    let mut lifted_items = 0usize;
    if let Some(items) = original_input.as_array() {
        for item in items {
            if item["type"] == "additional_tools"
                && item
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| !tools.is_empty())
            {
                lifted_items += 1;
                lifted_tools.extend(
                    item["tools"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|tool| tool.is_object())
                        .cloned(),
                );
            } else {
                kept_input.push(item.clone());
            }
        }
        if lifted_items == 0 || lifted_items >= items.len() {
            lifted_tools.clear();
            lifted_items = 0;
        }
    }
    let mut merged_tools = original_tools.clone();
    for tool in &lifted_tools {
        if !merged_tools.contains(tool) {
            merged_tools.push(tool.clone());
        }
    }
    if merged_tools.is_empty()
        || !merged_tools.iter().any(|tool| {
            matches!(
                tool["type"].as_str(),
                Some("namespace" | "custom" | "tool_search")
            )
        })
    {
        return false;
    }
    let discovered = tool_search_output_tools(&original_input);
    let discovered_names = tool_search_output_tool_names(&discovered);
    let (flattened, stats) =
        sanitize_tools_with_stats(&merged_tools, &discovered, &discovered_names, true);
    if (flattened == original_tools || flattened.is_empty()) && lifted_items == 0 {
        return false;
    }
    object.insert("tools".into(), Value::Array(flattened.clone()));
    let names = kept_names(&flattened);
    if let Some(choice) = object.get("tool_choice").cloned() {
        match sanitize_adapter_tool_choice(&choice, &names) {
            Some(value) => {
                object.insert("tool_choice".into(), value);
            }
            None => {
                object.remove("tool_choice");
            }
        }
    }
    if lifted_items > 0 {
        object.insert("input".into(), Value::Array(kept_input));
    }
    let mut extra_body = object
        .get("extra_body")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    extra_body.insert("tools".into(), Value::Array(flattened));
    object.insert("extra_body".into(), Value::Object(extra_body));
    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert("responses_tool_adapter_attempted".into(), true.into());
    metadata.insert(
        "responses_tool_adapter_fallback_reason".into(),
        "native_namespaced_custom_tools_unsupported".into(),
    );
    metadata.insert("responses_tool_adapter_tool_sanitized".into(), stats);
    object.insert("litellm_metadata".into(), Value::Object(metadata));
    true
}

const RESPONSES_BRIDGE_MARKER_KEYS: [&str; 3] = [
    "x-young-router-responses-namespace",
    "x-young-router-responses-custom-tool",
    "x-young-router-responses-tool-search-execution",
];

fn flatten_namespace_declarations_for_wire(tools: &[Value]) -> (Vec<Value>, Vec<String>, usize) {
    let mut flattened = Vec::new();
    let mut namespaces = Vec::new();
    let mut seen_names = HashSet::new();
    let mut flattened_tool_count = 0usize;

    fn visit(
        tool: &Value,
        inherited_namespace: Option<&str>,
        namespaces: &mut Vec<String>,
        flattened: &mut Vec<Value>,
        seen_names: &mut HashSet<String>,
        flattened_tool_count: &mut usize,
    ) {
        if !tool.is_object() {
            return;
        }
        if tool.get("type").and_then(Value::as_str) == Some("namespace") {
            let namespace = tool
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .or(inherited_namespace);
            if let Some(namespace) = namespace
                && !namespaces.iter().any(|seen| seen == namespace)
            {
                namespaces.push(namespace.to_owned());
            }
            if let Some(children) = tool.get("tools").and_then(Value::as_array) {
                for child in children {
                    visit(
                        child,
                        namespace,
                        namespaces,
                        flattened,
                        seen_names,
                        flattened_tool_count,
                    );
                }
            }
            return;
        }

        let mut updated = tool.clone();
        if let Some(name) = updated.get("name").and_then(Value::as_str)
            && seen_names.contains(name)
        {
            return;
        }
        if let Some(object) = updated.as_object_mut() {
            for marker in RESPONSES_BRIDGE_MARKER_KEYS {
                object.remove(marker);
            }
        }
        if let Some(name) = updated.get("name").and_then(Value::as_str) {
            seen_names.insert(name.to_owned());
        }
        if inherited_namespace.is_some() {
            *flattened_tool_count += 1;
        }
        flattened.push(updated);
    }

    for tool in tools {
        visit(
            tool,
            None,
            &mut namespaces,
            &mut flattened,
            &mut seen_names,
            &mut flattened_tool_count,
        );
    }
    (flattened, namespaces, flattened_tool_count)
}

/// Port of `_with_responses_native_client_tool_passthrough` for a native
/// Responses route: lifts Codex `additional_tools` items onto the top-level
/// declaration list on compatible gateways whose declared client-tool support
/// is unknown, and flattens namespace declarations for a Codex compaction that
/// cannot carry them (keeping signed input items untouched).  Returns None when
/// the body needs no rewrite.
pub(crate) fn prepare_responses_native_client_tool_passthrough(
    body: &Value,
    api_base_host: &str,
    model_info: &Value,
    is_compaction: bool,
    tool_adapter_attempted: bool,
) -> Option<Value> {
    let mut object = body.as_object()?.clone();
    if body
        .get("use_chat_completions_api")
        .and_then(Value::as_bool)
        == Some(true)
        || tool_adapter_attempted
        || api_base_host == "api.openai.com"
    {
        return None;
    }
    let support: Option<bool> = model_info
        .get("supports_responses_client_tools")
        .and_then(Value::as_bool);

    if support == Some(false) && !is_compaction {
        return None;
    }

    let input_value = body.get("input").cloned().unwrap_or(Value::Null);
    let mut updated_input = input_value.clone();
    let mut lifted_items = 0usize;
    let mut lifted_tools: Vec<Value> = Vec::new();
    if support.is_none() || (support == Some(false) && is_compaction) {
        if let Some(items) = input_value.as_array() {
            let mut kept = Vec::new();
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
                    if let Some(item_tools) = item.get("tools").and_then(Value::as_array) {
                        lifted_items += 1;
                        lifted_tools
                            .extend(item_tools.iter().filter(|tool| tool.is_object()).cloned());
                        continue;
                    }
                }
                kept.push(item.clone());
            }
            if lifted_items == 0 || lifted_items >= items.len() {
                updated_input = input_value.clone();
                lifted_items = 0;
                lifted_tools.clear();
            } else {
                updated_input = Value::Array(kept);
            }
        }
    }

    let mut merged_tools: Vec<Value> = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for tool in &lifted_tools {
        if !merged_tools.contains(tool) {
            merged_tools.push(tool.clone());
        }
    }
    let is_nested = |tool: &Value| {
        matches!(
            tool.get("type").and_then(Value::as_str),
            Some("namespace" | "custom" | "tool_search")
        )
    };
    let has_client_tool = !lifted_tools.is_empty() || merged_tools.iter().any(is_nested);
    if !has_client_tool || merged_tools.is_empty() {
        return None;
    }

    let has_nested_client_tool = merged_tools.iter().any(is_nested);
    let mut flattened_stats: Option<(Vec<String>, usize)> = None;
    if is_compaction && support != Some(true) && has_nested_client_tool {
        let (flat_tools, namespaces, flattened_count) =
            flatten_namespace_declarations_for_wire(&merged_tools);
        if flat_tools != merged_tools || lifted_items > 0 {
            merged_tools = flat_tools;
            flattened_stats = Some((namespaces, flattened_count));
        }
    }

    let existing_extra_body = object.get("extra_body").cloned();
    let mut extra_body = existing_extra_body
        .as_ref()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if extra_body.get("tools") != Some(&Value::Array(merged_tools.clone())) {
        extra_body.insert("tools".into(), Value::Array(merged_tools.clone()));
    }
    let extra_body_changed =
        existing_extra_body.as_ref() != Some(&Value::Object(extra_body.clone()));
    object.insert("extra_body".into(), Value::Object(extra_body));

    let mut passthrough_metadata = json!({
        "tool_count": merged_tools.len(),
        "lifted_additional_tools_items": lifted_items,
        "lifted_tool_count": lifted_tools.len(),
    });
    if let Some((ref namespaces, flattened_count)) = flattened_stats {
        passthrough_metadata["flattened_tools"] = json!({
            "reason": "codex_compaction",
            "flattened_namespaces": namespaces,
            "flattened_tool_count": flattened_count,
        });
    }

    let existing_metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let already_recorded = existing_metadata.get("responses_native_client_tool_passthrough")
        == Some(&passthrough_metadata);
    if !extra_body_changed && lifted_items == 0 && already_recorded {
        return None;
    }

    if lifted_items > 0 {
        object.insert("input".into(), updated_input);
        object.insert("tools".into(), Value::Array(merged_tools.clone()));
    } else if flattened_stats.is_some() {
        object.insert("tools".into(), Value::Array(merged_tools.clone()));
    }
    if flattened_stats.is_some()
        && let Some(choice) = object.get("tool_choice").cloned()
    {
        let names: HashSet<String> = merged_tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect();
        match sanitize_adapter_tool_choice(&choice, &names) {
            Some(value) => {
                object.insert("tool_choice".into(), value);
            }
            None => {
                object.remove("tool_choice");
            }
        }
    }
    let mut updated_metadata = existing_metadata;
    updated_metadata.insert(
        "responses_native_client_tool_passthrough".into(),
        passthrough_metadata,
    );
    object.insert("litellm_metadata".into(), Value::Object(updated_metadata));
    Some(Value::Object(object))
}

pub(crate) fn needs_responses_tool_adapter(
    body: &Value,
    info: &Value,
    codex_request: bool,
    api_base_host: &str,
) -> bool {
    if info["supports_responses_function_tools"] == false {
        return false;
    }
    let supports_native = info["supports_responses_client_tools"]
        .as_bool()
        .unwrap_or(api_base_host == "api.openai.com" || !codex_request);
    if supports_native {
        return false;
    }
    has_responses_client_tools_requiring_bridge(body)
}

pub(crate) fn has_responses_client_tools_requiring_bridge(body: &Value) -> bool {
    let mut candidates = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let input = body.get("input").cloned().unwrap_or(Value::Null);
    candidates.extend(tool_search_output_tools(&input));
    candidates.extend(additional_tools(&input));
    candidates.iter().any(|tool| {
        matches!(
            tool.get("type").and_then(Value::as_str),
            Some("namespace" | "custom" | "tool_search")
        )
    })
}

pub(crate) fn is_native_client_tools_unsupported(status: u16, bytes: &[u8], body: &Value) -> bool {
    if !matches!(status, 400 | 422) || !has_responses_client_tools_requiring_bridge(body) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if terminal_prompt_or_policy_text(&text) {
        return false;
    }
    if text.is_empty()
        || [
            "authentication",
            "api key",
            "unauthorized",
            "permission denied",
            "insufficient_quota",
            "insufficient quota",
            "quota exceeded",
            "rate limit",
            "too many requests",
            "billing",
            "connection error",
            "connection refused",
            "network error",
            "timed out",
            "timeout",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return false;
    }
    let client_marker = [
        "namespace",
        "tool_search",
        "tool search",
        "additional_tools",
        "additional tools",
        "custom tool",
        "\"custom\"",
        "'custom'",
        "`custom`",
        "type=custom",
        "type: custom",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    if !client_marker {
        return false;
    }
    [
        "no endpoints found that support",
        "unsupported tool",
        "unsupported tool type",
        "tool type is unsupported",
        "tool type is not supported",
        "tool type not supported",
        "tool is not supported",
        "tools are not supported",
        "does not support tool",
        "doesn't support tool",
        "unknown tool",
        "unrecognized tool",
        "invalid tool",
        "invalid tool type",
        "invalid_union",
        "invalid_type",
        "invalid value",
        "invalid_value",
        "literal_error",
        "expected one of",
        "must be one of",
        "should be one of",
        "supported values",
        "allowed values",
        "extra_forbidden",
        "extra inputs are not permitted",
        "not allowed inside a namespace",
        "not allowed in a namespace",
        "not allowed within a namespace",
        "not allowed inside namespaces",
        "not allowed in namespaces",
        "not supported inside a namespace",
        "not supported in a namespace",
        "not supported inside namespaces",
        "not supported in namespaces",
        "cannot be used inside a namespace",
        "cannot be used in a namespace",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

/// The original retries an explicit tool choice once as auto before reading a
/// generic "invalid parameter combination" 400 as evidence that the client
/// tool declaration itself is unsupported.
pub(crate) fn is_native_client_tools_unsupported_after_forced_choice(
    status: u16,
    bytes: &[u8],
    body: &Value,
) -> bool {
    if !matches!(status, 400 | 422) || !has_responses_client_tools_requiring_bridge(body) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.is_empty() || terminal_prompt_or_policy_text(&text) {
        return false;
    }
    [
        "请求参数组合无效",
        "invalid parameter combination",
        "invalid parameters combination",
        "invalid combination of parameters",
        "invalid request parameter combination",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

/// The original gives a function-tool declaration that spells out an explicit
/// ``strict: false`` one narrowly bounded schema-compatibility retry. Some
/// gateways reject the explicit member while accepting the equivalent omitted
/// form, so the retry removes only that member and keeps the schema intact.
/// Explicit ``strict: true`` is preserved.
pub(crate) const FUNCTION_TOOL_SCHEMA_COMPAT_RETRY_METADATA_KEY: &str =
    "responses_function_tool_schema_compat_retry";

pub(crate) fn is_function_tool_schema_compat_error(status: u16, bytes: &[u8]) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    [
        "请求参数组合无效",
        "参数组合无效",
        "invalid parameter combination",
        "invalid parameters combination",
        "invalid combination of parameters",
        "invalid schema",
        "schema validation",
        "schema is invalid",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

/// Return a copy of *body* without explicit ``strict: false`` on function
/// tool declarations, or ``None`` when there is nothing to change or the
/// retry marker is already set. The original deep-copies the tool list so the
/// caller's body is never mutated.
pub(crate) fn function_tool_schema_compat_retry_body(body: &Value) -> Option<Value> {
    if body
        .get("litellm_metadata")
        .and_then(|value| value.get(FUNCTION_TOOL_SCHEMA_COMPAT_RETRY_METADATA_KEY))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return None;
    }
    if body.get("tools").and_then(Value::as_array).is_none() {
        return None;
    }
    let mut updated = body.clone();
    let mut changed = false;
    for tool in updated.get_mut("tools")?.as_array_mut()? {
        let Some(object) = tool.as_object_mut() else {
            continue;
        };
        if object.get("type").and_then(Value::as_str) == Some("function")
            && object.get("strict").and_then(Value::as_bool) == Some(false)
        {
            object.remove("strict");
            changed = true;
        }
        if let Some(function) = object.get_mut("function").and_then(Value::as_object_mut)
            && function.get("strict").and_then(Value::as_bool) == Some(false)
        {
            function.remove("strict");
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    let metadata = updated
        .as_object_mut()?
        .entry("litellm_metadata")
        .or_insert_with(|| json!({}));
    if let Some(metadata) = metadata.as_object_mut() {
        metadata.insert(
            FUNCTION_TOOL_SCHEMA_COMPAT_RETRY_METADATA_KEY.into(),
            Value::Bool(true),
        );
    }
    Some(updated)
}

pub(crate) fn terminal_prompt_or_policy_text(text: &str) -> bool {
    [
        "content_policy",
        "content policy",
        "content-policy",
        "contentpolicy",
        "content management policy",
        "content filtering",
        "content filter",
        "policy_violation",
        "policy violation",
        "safety policy",
        "safety system",
        "safety guidelines",
        "safety_violation",
        "prompt violates",
        "prompt violation",
        "violates our policy",
        "violates the policy",
        "violates policy",
        "violates safety",
        "violates content",
        "request violates",
        "input violates",
        "blocked by safety",
        "blocked for safety",
        "blocked due to safety",
        "blocked_content",
        "content moderation",
        "moderation blocked",
        "unsafe prompt",
        "unsafe content",
        "considered high risk",
        "classified as high risk",
        "high-risk request",
        "high risk request",
        "not allowed by policy",
        "disallowed content",
        "disallowed prompt",
        "responsible ai policy",
        "policy reasons",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

/// A Responses endpoint rejected the Responses request shape itself.  This is
/// the original same-route fallback trigger for an otherwise Chat-capable
/// deployment.
pub(crate) fn is_responses_schema_unsupported(status: u16, bytes: &[u8]) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.is_empty() || terminal_prompt_or_policy_text(&text) {
        return false;
    }
    let names_request = [
        "invalid responses api request",
        "invalid_prompt",
        "responses api request",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    names_request
        && [
            "invalid_union",
            "invalid_type",
            "invalid_value",
            "invalid input: expected",
            "expected string, received array",
            "expected array, received undefined",
            "expected object, received",
            "expected string",
            "expected array",
        ]
        .iter()
        .any(|marker| text.contains(marker))
}

pub(crate) fn is_responses_endpoint_not_found(status: u16, bytes: &[u8]) -> bool {
    status == 404
        && String::from_utf8_lossy(bytes)
            .to_ascii_lowercase()
            .contains("not found")
}

/// A Responses parser refused the top-level input shape some Chat-only or
/// partial Responses implementations cannot decode (observed live on
/// MiniMax's Go gateway as "input is neither string nor array of items:
/// Mismatch type string ...").  It names the Responses request shape, so a
/// Chat-capable deployment can retry the same route over Chat.
pub(crate) fn is_responses_input_shape_unsupported(status: u16, bytes: &[u8]) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    text.contains("input is neither string nor array of items")
        || (text.contains("mismatch type") && text.contains("input") && text.contains("string"))
}

pub(crate) fn responses_chat_bridge_retry_reason(
    status: u16,
    bytes: &[u8],
) -> Option<&'static str> {
    if is_responses_endpoint_not_found(status, bytes) {
        Some("responses_endpoint_not_found")
    } else if is_responses_schema_unsupported(status, bytes)
        || is_responses_input_shape_unsupported(status, bytes)
    {
        Some("responses_schema_unsupported")
    } else {
        None
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

fn payload_has_visible_text(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.replace('\u{200b}', "").trim().is_empty(),
        Value::Array(items) => items.iter().any(payload_has_visible_text),
        Value::Object(object) => {
            for key in ["output_text", "text", "content", "delta"] {
                match object.get(key) {
                    Some(Value::String(text))
                        if !text.replace('\u{200b}', "").trim().is_empty() =>
                    {
                        return true;
                    }
                    Some(Value::Array(_)) => {
                        if object.get(key).is_some_and(payload_has_visible_text) {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            for key in [
                "output", "choices", "message", "messages", "item", "response", "data",
            ] {
                if object
                    .get(key)
                    .is_some_and(|item| item.is_object() || item.is_array())
                    && object.get(key).is_some_and(payload_has_visible_text)
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn payload_has_tool_activity(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(payload_has_tool_activity),
        Value::Object(object) => {
            if object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| {
                    kind.ends_with("_call")
                        || matches!(kind, "function_call" | "tool_call" | "custom_tool_call")
                })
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

/// The bridge success path calls this on responses produced from Chat.
pub(crate) fn response_is_effectively_empty(response: &Value) -> bool {
    let Some(object) = response.as_object() else {
        return false;
    };
    if !["output", "output_text", "choices", "content", "message"]
        .iter()
        .any(|key| object.contains_key(*key))
    {
        return false;
    }
    !(payload_has_visible_text(response) || payload_has_tool_activity(response))
}

pub(crate) fn response_types(response: &Value) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            Value::Object(object) => {
                if let Some(kind) = object.get("type").and_then(Value::as_str) {
                    out.push(kind.to_owned());
                }
                for item in object.values() {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(response, &mut out);
    out
}

pub(crate) fn append_empty_retry_instruction(body: &mut Value) {
    const NOTE: &str = "Responses compatibility note: the previous bridged chat response was empty. Return a non-empty assistant message for the user, or call an available tool if more work is required. Do not return an empty message.";
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) {
        if let Some(first) = messages
            .first_mut()
            .filter(|message| message["role"] == "system")
        {
            match first.get_mut("content") {
                Some(Value::String(content)) => {
                    if !content.contains(NOTE) {
                        if content.trim().is_empty() {
                            *content = NOTE.to_owned();
                        } else {
                            let existing = content.trim_end().to_owned();
                            *content = format!("{existing}\n\n{NOTE}");
                        }
                    }
                }
                Some(Value::Array(parts)) => {
                    if !parts.iter().any(|part| {
                        part["text"]
                            .as_str()
                            .is_some_and(|text| text.contains(NOTE))
                    }) {
                        parts.push(json!({"type":"text","text":NOTE}));
                    }
                }
                _ => {}
            }
        } else {
            messages.insert(0, json!({"role":"system","content":NOTE}));
        }
        return;
    }
    let existing = object
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end();
    if !existing.is_empty() {
        if !existing.contains(NOTE) {
            object.insert(
                "instructions".into(),
                format!("{existing}\n\n{NOTE}").into(),
            );
        }
    } else {
        object.insert("instructions".into(), NOTE.into());
    }
}

/// The original retries Hosted web search on the Chat surface only after the
/// native Responses endpoint refuses that declaration.  This predicate keeps
/// transient, quota and authentication failures out of that compatibility
/// retry.
pub(crate) fn is_native_web_search_unsupported(
    status: u16,
    bytes: &[u8],
    request_has_hosted_web_search: bool,
) -> bool {
    if !matches!(status, 400 | 404 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.is_empty() {
        return false;
    }
    if terminal_prompt_or_policy_text(&text) {
        return false;
    }
    let disallowed = [
        "quota",
        "credit",
        "billing",
        "authentication",
        "unauthorized",
        "permission",
        "forbidden",
        "api key",
        "timed out",
        "timeout",
        "temporarily",
        "provider search",
        "search provider",
        "provider-search",
        "fetch failed",
        "search failed",
        "search error",
        "exa",
        "tavily",
        "brave search",
        "duckduckgo",
    ];
    if disallowed.iter().any(|marker| text.contains(marker)) {
        return false;
    }
    let mentions_search = [
        "web_search",
        "web search",
        "web_search_preview",
        "hosted web search",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    let refusal = [
        "unsupported",
        "not supported",
        "does not support",
        "not support",
        "unsupported tool",
        "invalid tool",
        "unknown tool",
        "unrecognized tool",
        "tool type",
        "invalid_request_error",
        "not found",
        "unrecognized",
        "unknown",
        "input_schema",
        "input schema",
        "schema type error",
        "类型错误",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    (mentions_search || request_has_hosted_web_search) && refusal
}

pub(crate) fn has_hosted_web_search(body: &Value) -> bool {
    responses_hosted_tool_plan(Some(body), None).hosted_web_search
}

/// Mirrors the original route-trace tool type summary used by bridge traces.
pub(crate) fn trace_tool_types(tools: &Value) -> Vec<String> {
    let Some(items) = tools.as_array() else {
        return Vec::new();
    };
    let mut types = Vec::new();
    for tool in items.iter().take(20) {
        let Some(kind) = tool.get("type").and_then(Value::as_str) else {
            continue;
        };
        if !kind.is_empty() && !types.iter().any(|seen| seen == kind) {
            types.push(kind.to_owned());
        }
    }
    types
}

/// Mirrors the original route-trace tool name summary, including nested
/// namespace declarations while keeping its depth and cardinality bounds.
pub(crate) fn trace_tool_names(tools: &Value) -> Vec<String> {
    fn visit(tool: &Value, depth: usize, names: &mut Vec<String>) {
        if depth > 2 || names.len() >= 40 {
            return;
        }
        let Some(object) = tool.as_object() else {
            return;
        };
        let name = if object.get("type").and_then(Value::as_str) == Some("function") {
            object
                .get("function")
                .and_then(Value::as_object)
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .or_else(|| object.get("name").and_then(Value::as_str))
        } else {
            object.get("name").and_then(Value::as_str)
        };
        if let Some(name) = name
            && !name.is_empty()
            && !names.iter().any(|seen| seen == name)
            && names.len() < 40
        {
            names.push(name.to_owned());
        }
        if let Some(children) = object.get("tools").and_then(Value::as_array) {
            for child in children.iter().take(40) {
                visit(child, depth + 1, names);
                if names.len() >= 40 {
                    break;
                }
            }
        }
    }
    let Some(items) = tools.as_array() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for tool in items.iter().take(80) {
        visit(tool, 0, &mut names);
        if names.len() >= 40 {
            break;
        }
    }
    names
}

const HOSTED_COMPUTER_TOOL_TYPES: [&str; 1] = ["computer"];
const TOOL_SEARCH_BRIDGE_FUNCTION_NAME: &str = "tool_search";
const BROWSER_COMPUTER_CLIENT_NAMESPACE_NAMES: [&str; 12] = [
    "browser",
    "browser_use",
    "chrome",
    "chrome_browser",
    "cua_repl",
    "mcp__browser",
    "mcp__browser_use",
    "mcp__chrome",
    "mcp__computer_use",
    "mcp__cua_repl",
    "mcp__node_repl",
    "node_repl",
];
const BROWSER_COMPUTER_CLIENT_FUNCTION_NAMES: [&str; 11] = [
    "click",
    "drag",
    "get_app_state",
    "list_apps",
    "perform_secondary_action",
    "press_key",
    "scroll",
    "select_text",
    "set_value",
    "turn_ended",
    "type_text",
];

fn bridge_tool_candidates(body: &Value) -> Vec<Value> {
    let input = body.get("input").cloned().unwrap_or(Value::Null);
    let mut tools = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    tools.extend(additional_tools(&input));
    tools.extend(tool_search_output_tools(&input));
    tools
}

/// Tool plan the original computes once per request before choosing between a
/// native Responses call, a Responses tool adapter and the Chat bridge.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct HostedToolPlan {
    pub hosted_computer: bool,
    pub hosted_web_search: bool,
    pub hosted_web_search_preview: bool,
    pub client_namespaces: Vec<String>,
    pub client_functions: Vec<String>,
    pub passthrough_tools: Vec<Value>,
}

fn append_unique_string(target: &mut Vec<String>, value: Option<&Value>) {
    let Some(text) = value.and_then(Value::as_str) else {
        return;
    };
    let normalized = text.trim();
    if !normalized.is_empty() && !target.iter().any(|seen| seen == normalized) {
        target.push(normalized.to_owned());
    }
}

fn python_name_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

fn declared_tool_name<'a>(function: Option<&'a Value>, tool: &'a Value) -> Option<&'a Value> {
    let function_name = function
        .and_then(Value::as_object)
        .and_then(|function| function.get("name"));
    match function_name {
        Some(value) if python_name_truthy(value) => Some(value),
        _ => tool.get("name"),
    }
}

fn visit_hosted_tool(plan: &mut HostedToolPlan, tool: &Value) {
    let Some(object) = tool.as_object() else {
        return;
    };
    let tool_type = object.get("type").and_then(Value::as_str);
    if let Some(kind) = tool_type
        && HOSTED_WEB_SEARCH_TYPES.contains(&kind)
    {
        plan.hosted_web_search = true;
        if kind == "web_search_preview" {
            plan.hosted_web_search_preview = true;
        }
        return;
    }
    if let Some(kind) = tool_type
        && HOSTED_COMPUTER_TOOL_TYPES.contains(&kind)
    {
        plan.hosted_computer = true;
        return;
    }
    match tool_type {
        Some("namespace") => {
            append_unique_string(&mut plan.client_namespaces, object.get("name"));
            for child in object
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if !child.is_object() {
                    continue;
                }
                append_unique_string(
                    &mut plan.client_functions,
                    declared_tool_name(child.get("function"), child),
                );
            }
            plan.passthrough_tools.push(tool.clone());
        }
        Some("function") => {
            let function = object.get("function");
            append_unique_string(
                &mut plan.client_functions,
                declared_tool_name(function, tool),
            );
            plan.passthrough_tools.push(tool.clone());
        }
        Some("tool_search") => {
            let name = json!(TOOL_SEARCH_BRIDGE_FUNCTION_NAME);
            append_unique_string(&mut plan.client_functions, Some(&name));
            plan.passthrough_tools.push(tool.clone());
        }
        Some("custom") => {
            append_unique_string(&mut plan.client_functions, object.get("name"));
            plan.passthrough_tools.push(tool.clone());
        }
        _ => plan.passthrough_tools.push(tool.clone()),
    }
}

pub(crate) fn responses_hosted_tool_plan(
    request: Option<&Value>,
    outer_request: Option<&Value>,
) -> HostedToolPlan {
    let mut plan = HostedToolPlan::default();
    for request in [request, outer_request] {
        let Some(request) = request else {
            continue;
        };
        if !request.is_object() {
            continue;
        }
        if request.get("web_search_options").is_some() {
            plan.hosted_web_search = true;
        }
        if let Some(tools) = request.get("tools").and_then(Value::as_array) {
            for tool in tools {
                visit_hosted_tool(&mut plan, tool);
            }
        }
        let input = request.get("input").unwrap_or(&Value::Null);
        for discovered in tool_search_output_tools(input) {
            visit_hosted_tool(&mut plan, &discovered);
        }
        for additional in additional_tools(input) {
            visit_hosted_tool(&mut plan, &additional);
        }
    }
    plan
}

pub(crate) fn request_has_hosted_computer(body: &Value) -> bool {
    responses_hosted_tool_plan(Some(body), None).hosted_computer
}

fn tool_contains_browser_computer_client(tool: &Value) -> bool {
    match tool.get("type").and_then(Value::as_str) {
        Some("namespace") => {
            if tool
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| {
                    BROWSER_COMPUTER_CLIENT_NAMESPACE_NAMES
                        .contains(&name.to_ascii_lowercase().as_str())
                })
            {
                return true;
            }
            tool.get("tools")
                .and_then(Value::as_array)
                .is_some_and(|children| children.iter().any(tool_contains_browser_computer_client))
        }
        Some("function") => {
            let name = tool
                .get("function")
                .and_then(Value::as_object)
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .or_else(|| tool.get("name").and_then(Value::as_str));
            name.is_some_and(|name| BROWSER_COMPUTER_CLIENT_FUNCTION_NAMES.contains(&name))
        }
        _ => false,
    }
}

pub(crate) fn request_has_browser_computer_client_tool(body: &Value) -> bool {
    bridge_tool_candidates(body)
        .iter()
        .any(tool_contains_browser_computer_client)
}

/// A hosted `computer` declaration is only useful to an upstream that serves
/// it natively.  The Chat bridge drops hosted tools, so it must not silently
/// turn a request that asked for computer use into an ordinary answer.
pub(crate) fn request_hosted_computer_blocks_chat_bridge(body: &Value) -> bool {
    request_has_hosted_computer(body) && !request_has_browser_computer_client_tool(body)
}

pub(crate) fn is_native_hosted_computer_unsupported(
    status: u16,
    bytes: &[u8],
    body: &Value,
) -> bool {
    if !matches!(status, 400 | 404 | 422) || !request_has_hosted_computer(body) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.is_empty() || terminal_prompt_or_policy_text(&text) {
        return false;
    }
    let tool_marker = [
        "computer",
        "computer_use",
        "computer-use",
        "hosted browser",
        "hosted tool",
        "tool type",
        "invalid_prompt",
        "invalid_union",
        "invalid_type",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    tool_marker
        && [
            "unsupported",
            "not supported",
            "does not support",
            "not support",
            "unsupported tool",
            "invalid tool",
            "unknown tool",
            "unrecognized tool",
            "invalid responses api request",
            "invalid_prompt",
            "invalid_union",
            "invalid_type",
            "expected string, received array",
            "expected array, received undefined",
            "tool type",
            "invalid_request_error",
            "not found",
            "unrecognized",
            "unknown",
        ]
        .iter()
        .any(|marker| text.contains(marker))
}

const HOSTED_COMPUTER_UNAVAILABLE_MESSAGE: &str =
    "hosted computer use is unavailable for this route.";

pub(crate) fn hosted_computer_unavailable_payload(body: &Value) -> Value {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let message_id = format!("msg_hosted_tool_unsupported_{epoch}");
    json!({
        "id": format!("resp_hosted_tool_unsupported_{}_{epoch}", std::process::id()),
        "object": "response",
        "created_at": SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        "status": "completed",
        "model": body.get("model").and_then(Value::as_str).unwrap_or("unknown"),
        "output_text": HOSTED_COMPUTER_UNAVAILABLE_MESSAGE,
        "output": [{
            "id": message_id,
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": HOSTED_COMPUTER_UNAVAILABLE_MESSAGE,
                "annotations": []
            }]
        }],
        "usage": {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0}
    })
}

pub(crate) fn hosted_computer_unavailable_response(body: &Value) -> Response {
    let payload = hosted_computer_unavailable_payload(body);
    if body.get("stream").and_then(Value::as_bool) != Some(true) {
        return axum::Json(payload).into_response();
    }
    let item = payload["output"][0].clone();
    let mut created = payload.clone();
    created["status"] = "in_progress".into();
    created["output"] = json!([]);
    let mut added = item.clone();
    added["status"] = "in_progress".into();
    added["content"] = json!([]);
    let mut events = Vec::new();
    let mut add = |kind: &str, value: Value| {
        events.push(format!("event: {kind}\ndata: {value}\n\n"));
    };
    add("response.created", json!({"response": created}));
    add(
        "response.output_item.added",
        json!({"output_index": 0, "item": added}),
    );
    add(
        "response.content_part.added",
        json!({
            "item_id": item["id"],
            "output_index": 0,
            "content_index": 0,
            "part": {"type": "output_text", "text": "", "annotations": []}
        }),
    );
    add(
        "response.output_text.delta",
        json!({
            "item_id": item["id"],
            "output_index": 0,
            "content_index": 0,
            "delta": HOSTED_COMPUTER_UNAVAILABLE_MESSAGE
        }),
    );
    add(
        "response.output_text.done",
        json!({
            "item_id": item["id"],
            "output_index": 0,
            "content_index": 0,
            "text": HOSTED_COMPUTER_UNAVAILABLE_MESSAGE
        }),
    );
    add(
        "response.content_part.done",
        json!({
            "item_id": item["id"],
            "output_index": 0,
            "content_index": 0,
            "part": item["content"][0]
        }),
    );
    add(
        "response.output_item.done",
        json!({"output_index": 0, "item": item}),
    );
    add("response.completed", json!({"response": payload}));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(events.concat()))
        .unwrap()
}

fn valid_chat_tool_name(value: Option<&str>) -> Option<&str> {
    let value = value?.trim();
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    valid.then_some(value)
}

fn sanitize_schema(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(sanitize_schema).collect()),
        Value::Object(object) => {
            let mut next = Map::new();
            for (key, item) in object {
                if key == "enum" && item.as_array().is_some_and(Vec::is_empty) {
                    continue;
                }
                next.insert(key.clone(), sanitize_schema(item));
            }
            if next.contains_key("$ref") {
                next.remove("type");
            }
            Value::Object(next)
        }
        _ => value.clone(),
    }
}

fn function_parameters(value: Option<&Value>) -> Value {
    let mut normalized = value.map(sanitize_schema).unwrap_or_else(|| json!({}));
    if !normalized.is_object() {
        normalized = json!({});
    }
    let object = normalized.as_object_mut().unwrap();
    object.entry("type").or_insert_with(|| "object".into());
    if !object.get("properties").is_some_and(Value::is_object) {
        object.insert("properties".into(), json!({}));
    }
    object.entry("required").or_insert_with(|| json!([]));
    normalized
}

fn tool_description(tool: &Value, namespace: Option<&str>) -> Option<String> {
    let function = tool.get("function").and_then(Value::as_object);
    let raw = tool
        .get("description")
        .and_then(Value::as_str)
        .or_else(|| {
            function
                .and_then(|f| f.get("description"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let mut description = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = function
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .or_else(|| tool.get("name").and_then(Value::as_str))
        .unwrap_or("");
    let mut notes: Vec<String> = Vec::new();
    match name {
        "exec_command" | "shell" => {
            notes.push("Use this local shell tool to inspect repository files, list paths, search text, and run project commands.".into());
            if name == "exec_command" {
                notes.push("When preparing an edit, collect independent file reads in one command where practical.".into());
            }
        }
        "exec" if tool["type"] == "custom" => notes.push("The raw input to this tool must be executable JavaScript for the code-mode runtime. In one script, run independent searches and reads with await Promise.allSettled([...]) and emit each result with text(...). Wait for the reads before editing. Combine related edits across files or hunks with text(await tools.apply_patch(patchText)). Never pass a bare *** Begin Patch block as the tool input.".into()),
        "write_stdin" => notes.push("Use this only to continue a running exec_command session.".into()),
        "apply_patch" if tool["type"] == "custom" => {
            description = description
                .replace("This is a FREEFORM tool, so do not wrap the patch in JSON.", "")
                .trim()
                .to_owned();
            notes.push("Use this for file edits after inspecting the current files. Pass the entire *** Begin Patch through *** End Patch block as one string in the input field. Combine related edits known from the current context in one patch with multiple files and multiple hunks. If a patch fails because the context no longer matches, re-read the affected files and rebuild one patch for the remaining edits. Verify the edited files after applying it.".into());
        }
        "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource" => {
            notes.push("Use this for MCP resources, not normal workspace files.".into())
        }
        _ => {}
    }
    if let Some(namespace) = namespace.filter(|name| !name.is_empty()) {
        let namespace_note =
            format!("This tool was originally exposed under the {namespace} namespace.");
        notes.push(namespace_note);
    }
    if notes.is_empty() {
        return (!description.is_empty()).then_some(description);
    }
    let note = notes.join(" ");
    if description.contains(&note) {
        Some(description)
    } else if description.is_empty() {
        Some(note)
    } else {
        Some(format!("{description} {note}"))
    }
}

fn bridge_function(tool: &Value) -> Option<Value> {
    if tool["type"] != "function" {
        return None;
    }
    let function = tool.get("function").and_then(Value::as_object);
    let name = valid_chat_tool_name(
        function
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .or_else(|| tool.get("name").and_then(Value::as_str)),
    )?;
    let parameters = function
        .and_then(|value| value.get("parameters"))
        .or_else(|| tool.get("parameters"));
    let mut converted = json!({
        "type":"function",
        "name":name,
        "parameters":function_parameters(parameters),
    });
    if let Some(description) = tool_description(tool, None) {
        converted["description"] = description.into();
    }
    let strict = function
        .and_then(|value| value.get("strict"))
        .or_else(|| tool.get("strict"));
    if strict.is_some_and(Value::is_boolean) {
        converted["strict"] = strict.unwrap().clone();
    }
    for key in ["cache_control", "allowed_callers", "input_examples"] {
        if let Some(value) = tool.get(key) {
            converted[key] = value.clone();
        }
    }
    Some(converted)
}

fn bridge_custom(tool: &Value) -> Option<Value> {
    if tool["type"] != "custom" {
        return None;
    }
    let name = valid_chat_tool_name(tool.get("name").and_then(Value::as_str))?;
    let parameters = tool.get("parameters").filter(|value| value.is_object()).cloned().unwrap_or_else(|| {
        json!({"type":"object","properties":{"input":{"type":"string","description":"Raw custom tool input."}},"required":["input"],"additionalProperties":false})
    });
    let mut converted =
        json!({"type":"function","name":name,"parameters":function_parameters(Some(&parameters))});
    if let Some(description) = tool_description(tool, None) {
        converted["description"] = description.into();
    }
    Some(converted)
}

fn bridge_tool_search(tool: &Value) -> Option<Value> {
    if tool["type"] != "tool_search" {
        return None;
    }
    let parameters = tool.get("parameters").filter(|value| value.is_object()).cloned().unwrap_or_else(|| {
        json!({"type":"object","properties":{"query":{"type":"string","description":"Natural-language query for deferred tool discovery."},"limit":{"type":"number","description":"Maximum number of matching tools to return."}},"required":["query"],"additionalProperties":false})
    });
    let description = tool
        .get("description")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Search the client-side deferred tool registry and return matching tool definitions, such as Codex sub-agent tools.");
    Some(
        json!({"type":"function","name":"tool_search","description":description,"parameters":function_parameters(Some(&parameters))}),
    )
}

fn sanitize_tool(tool: &Value, discovered_names: &[String]) -> Vec<Value> {
    sanitize_tool_for(tool, discovered_names, false)
}

fn sanitize_tool_for(tool: &Value, discovered_names: &[String], keep_hosted: bool) -> Vec<Value> {
    if let Some(function) = bridge_function(tool) {
        return vec![function];
    }
    if let Some(custom) = bridge_custom(tool) {
        return vec![custom];
    }
    if let Some(search) = bridge_tool_search(tool) {
        return if discovered_names.is_empty() {
            vec![search]
        } else {
            vec![]
        };
    }
    if tool["type"] == "namespace" {
        let namespace = tool
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let mut converted = Vec::new();
        let mut seen = HashSet::new();
        for child in tool["tools"].as_array().into_iter().flatten() {
            let child = if let Some(function) = bridge_function(child) {
                function
            } else if let Some(custom) = bridge_custom(child) {
                custom
            } else {
                continue;
            };
            let Some(name) = child.get("name").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            if !seen.insert(name) {
                continue;
            }
            let mut child = child;
            if let Some(namespace) = namespace {
                if let Some(description) = tool_description(&child, Some(namespace)) {
                    child["description"] = description.into();
                }
            }
            converted.push(child);
        }
        return converted;
    }
    if PROVIDER_NATIVE_WEB_SEARCH_TYPES.contains(&tool["type"].as_str().unwrap_or("")) {
        return vec![tool.clone()];
    }
    if HOSTED_WEB_SEARCH_TYPES.contains(&tool["type"].as_str().unwrap_or("")) {
        return if keep_hosted {
            vec![tool.clone()]
        } else {
            vec![]
        };
    }
    vec![]
}

fn discovered_tool_to_chat(tool: &Value) -> Vec<Value> {
    sanitize_tool(tool, &[])
}

fn append_unique(target: &mut Vec<Value>, tool: Value, seen: &mut HashSet<String>) {
    let Some(name) = tool.get("name").and_then(Value::as_str) else {
        if !target.contains(&tool) {
            target.push(tool);
        }
        return;
    };
    if seen.insert(name.to_owned()) {
        target.push(tool);
    }
}

fn kept_names(tools: &[Value]) -> HashSet<String> {
    tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn sanitize_tool_choice(choice: &Value, kept: &HashSet<String>) -> Option<Value> {
    if kept.is_empty() {
        return None;
    }
    if let Some(value) = choice.as_str() {
        return Some(json!(if matches!(value, "auto" | "none" | "required") {
            value
        } else {
            "auto"
        }));
    }
    let Some(object) = choice.as_object() else {
        return Some(json!("auto"));
    };
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "auto" | "none" | "required") {
        return Some(json!(kind));
    }
    if matches!(kind, "function" | "custom") {
        let name = object
            .get("function")
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .or_else(|| object.get("name").and_then(Value::as_str));
        if let Some(name) = valid_chat_tool_name(name).filter(|name| kept.contains(*name)) {
            return Some(json!({"type":"function","function":{"name":name}}));
        }
        return Some(json!("auto"));
    }
    if PROVIDER_NATIVE_WEB_SEARCH_TYPES.contains(&kind) {
        return Some(choice.clone());
    }
    Some(json!("auto"))
}

fn sanitize_adapter_tool_choice(choice: &Value, kept: &HashSet<String>) -> Option<Value> {
    if kept.is_empty() {
        return None;
    }
    if let Some(value) = choice.as_str() {
        return Some(json!(if matches!(value, "auto" | "none" | "required") {
            value
        } else {
            "auto"
        }));
    }
    let Some(object) = choice.as_object() else {
        return Some(json!("auto"));
    };
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "auto" | "none" | "required") {
        return Some(choice.clone());
    }
    if matches!(kind, "function" | "custom") {
        let name = object
            .get("function")
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .or_else(|| object.get("name").and_then(Value::as_str));
        if let Some(name) = valid_chat_tool_name(name).filter(|name| kept.contains(*name)) {
            return Some(json!({"type":"function","name":name}));
        }
        return Some(json!("auto"));
    }
    if PROVIDER_NATIVE_WEB_SEARCH_TYPES.contains(&kind) {
        return Some(choice.clone());
    }
    if HOSTED_WEB_SEARCH_TYPES.contains(&kind) {
        return Some(json!("auto"));
    }
    Some(json!("auto"))
}

pub(crate) fn tool_search_output_tools(input: &Value) -> Vec<Value> {
    fn visit(value: &Value, out: &mut Vec<Value>, depth: usize) {
        if depth > 8 || out.len() >= 80 {
            return;
        }
        if let Some(items) = value.as_array() {
            for item in items {
                visit(item, out, depth + 1);
            }
        } else if let Some(object) = value.as_object() {
            if object.get("type").and_then(Value::as_str) == Some("tool_search_output") {
                for tool in object
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if out.len() < 80 {
                        out.push(tool.clone());
                    }
                }
                return;
            }
            for child in object.values() {
                if child.is_object() || child.is_array() {
                    visit(child, out, depth + 1);
                }
            }
        }
    }
    let mut out = Vec::new();
    visit(input, &mut out, 0);
    out
}

fn tool_search_output_tool_names(tools: &[Value]) -> Vec<String> {
    fn inspect(tool: &Value, out: &mut Vec<String>) {
        if let Some(name) = tool
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !out.iter().any(|found| found == name) {
                out.push(name.to_owned());
            }
        }
        for child in tool
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            inspect(child, out);
        }
    }
    let mut out = Vec::new();
    for tool in tools {
        inspect(tool, &mut out);
    }
    out
}

pub(crate) fn additional_tools(input: &Value) -> Vec<Value> {
    let mut tools = Vec::new();
    for item in input.as_array().into_iter().flatten() {
        if item.get("type").and_then(Value::as_str) != Some("additional_tools") {
            continue;
        }
        for tool in item
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if tool.is_object() {
                tools.push(tool.clone());
            }
        }
    }
    tools
}

fn flat_declarations(tools: &[Value]) -> (HashSet<String>, HashSet<String>) {
    fn visit(
        tool: &Value,
        inherited: Option<&str>,
        namespaces: &mut HashSet<String>,
        names: &mut HashSet<String>,
    ) {
        let Some(object) = tool.as_object() else {
            return;
        };
        let explicit = object
            .get(RESPONSES_BRIDGE_NAMESPACE_KEY)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let inherited_namespace = explicit.or(inherited);
        if object.get("type").and_then(Value::as_str) == Some("namespace") {
            let namespace = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .or(inherited_namespace);
            if let Some(namespace) = namespace {
                namespaces.insert(namespace.to_owned());
            }
            for child in object
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                visit(child, namespace, namespaces, names);
            }
            return;
        }
        if let Some(namespace) = inherited_namespace {
            namespaces.insert(namespace.to_owned());
        }
        if let Some(name) = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            names.insert(name.to_owned());
        }
    }
    let mut namespaces = HashSet::new();
    let mut names = HashSet::new();
    for tool in tools {
        visit(tool, None, &mut namespaces, &mut names);
    }
    (namespaces, names)
}

fn flat_tool_name(
    name: &str,
    namespace: Option<&str>,
    declared_namespaces: &HashSet<String>,
    declared_tools: &HashSet<String>,
) -> String {
    let name = name.trim();
    if declared_tools.contains(name) {
        return name.to_owned();
    }
    let mut declared = declared_namespaces
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    declared.sort_unstable();
    let candidates = namespace.into_iter().chain(declared);
    for namespace in candidates {
        let prefix = format!("{namespace}__");
        if let Some(child) = name.strip_prefix(&prefix) {
            if declared_tools.contains(child) {
                return child.to_owned();
            }
        }
    }
    let mut rest = name;
    while let Some((_, suffix)) = rest.split_once("__") {
        if declared_tools.contains(suffix) {
            return suffix.to_owned();
        }
        rest = suffix;
    }
    name.to_owned()
}

fn blank_assistant(item: &Value) -> bool {
    if item["type"] != "message" || item["role"] != "assistant" {
        return false;
    }
    match item.get("content") {
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Array(parts)) => !parts.iter().any(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        }),
        _ => true,
    }
}

fn delegation_task(output: &Value) -> Option<String> {
    let text = output.as_str()?;
    let envelope_start = text.find("<codex_delegation")?;
    let after_open = text[envelope_start..].find('>')? + envelope_start + 1;
    let envelope_end = text[after_open..].find("</codex_delegation")? + after_open;
    let envelope = &text[after_open..envelope_end];
    let input_start = envelope.find("<input")?;
    let after_input = envelope[input_start..].find('>')? + input_start + 1;
    let input_end = envelope[after_input..].find("</input")? + after_input;
    let task = envelope[after_input..input_end].trim();
    (!task.is_empty()).then(|| task.to_owned())
}

fn responses_function_tool_item_id(value: &Value, output: bool) -> Value {
    let Some(value) = value.as_str() else {
        return value.clone();
    };
    if value.is_empty() {
        return Value::String(value.to_owned());
    }
    let expected_prefix = if output { "fco_" } else { "fc_" };
    if value.starts_with(expected_prefix) {
        return Value::String(value.to_owned());
    }
    let replaced_prefix = if output { "ctco_" } else { "ctc_" };
    let suffix = value.strip_prefix(replaced_prefix).unwrap_or(value);
    Value::String(format!("{expected_prefix}{suffix}"))
}

#[derive(Default)]
struct AgentMessageItemStats {
    converted: usize,
    dropped_empty: usize,
    dropped_encrypted_parts: usize,
}

fn agent_message_portable_content(item: &Value) -> (Vec<Value>, usize) {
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
                match block.get("type") {
                    Some(Value::String(kind))
                        if matches!(kind.as_str(), "input_text" | "output_text") =>
                    {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.trim().is_empty()
                        {
                            parts.push(json!({"type":"input_text","text":text}));
                        }
                    }
                    Some(Value::String(kind)) if kind == "input_image" => {
                        parts.push(Value::Object(block.clone()));
                    }
                    Some(Value::String(kind)) if kind == "encrypted_content" => {
                        let encrypted = block
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !encrypted.trim().is_empty()
                            && encrypted
                                .chars()
                                .any(|character| character.is_whitespace() || !character.is_ascii())
                        {
                            parts.push(json!({"type":"input_text","text":encrypted}));
                        } else {
                            dropped_encrypted += 1;
                        }
                    }
                    None | Some(Value::Null) => {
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

fn agent_message_as_user_message(item: &Value) -> (Option<Value>, AgentMessageItemStats) {
    let (parts, dropped_encrypted) = agent_message_portable_content(item);
    let mut stats = AgentMessageItemStats {
        dropped_encrypted_parts: dropped_encrypted,
        ..AgentMessageItemStats::default()
    };
    if parts.is_empty() {
        stats.dropped_empty = 1;
        return (None, stats);
    }
    let mut converted = Map::new();
    converted.insert("type".into(), "message".into());
    converted.insert("role".into(), "user".into());
    converted.insert("content".into(), Value::Array(parts));
    if let Some(id) = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
    {
        converted.insert("id".into(), id.into());
    }
    stats.converted = 1;
    (Some(Value::Object(converted)), stats)
}

fn tool_record_identifiers(item: &Value) -> HashSet<String> {
    let Some(object) = item.as_object() else {
        return HashSet::new();
    };
    ["call_id", "id"]
        .into_iter()
        .filter_map(|key| object.get(key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn with_contiguous_responses_chat_tool_records(items: &[Value]) -> (Vec<Value>, usize) {
    let mut rewritten = Vec::with_capacity(items.len());
    let mut moved_barriers = 0usize;
    let mut index = 0usize;
    while index < items.len() {
        let item = &items[index];
        if !item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| matches!(kind, "function_call" | "custom_tool_call"))
        {
            rewritten.push(item.clone());
            index += 1;
            continue;
        }

        let group_start = index;
        let mut calls = Vec::new();
        let mut pending_calls = Vec::<HashSet<String>>::new();
        while index < items.len() {
            let item = &items[index];
            if !item
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "function_call" | "custom_tool_call"))
            {
                break;
            }
            calls.push(item.clone());
            pending_calls.push(tool_record_identifiers(item));
            index += 1;
        }

        if calls.len() < 2 || pending_calls.iter().any(HashSet::is_empty) {
            rewritten.extend(calls);
            continue;
        }

        let mut outputs = Vec::new();
        let mut barriers = Vec::new();
        while index < items.len() && !pending_calls.is_empty() {
            let item = &items[index];
            let kind = item.get("type").and_then(Value::as_str);
            if matches!(
                kind,
                Some("function_call_output" | "custom_tool_call_output")
            ) {
                let identifiers = tool_record_identifiers(item);
                let matching_call = pending_calls
                    .iter()
                    .position(|pending| !pending.is_disjoint(&identifiers));
                let Some(matching_call) = matching_call else {
                    break;
                };
                pending_calls.remove(matching_call);
                outputs.push(item.clone());
                index += 1;
                continue;
            }
            if matches!(kind, Some("function_call" | "custom_tool_call")) {
                break;
            }
            barriers.push(item.clone());
            index += 1;
        }

        if !pending_calls.is_empty() {
            rewritten.extend(items[group_start..index].iter().cloned());
            continue;
        }

        rewritten.extend(calls);
        rewritten.extend(outputs);
        moved_barriers += barriers.len();
        rewritten.extend(barriers);
    }
    (rewritten, moved_barriers)
}

/// Move tool-result images into adjacent user-message image parts.
///
/// Mirrors the original `_with_responses_tool_output_images`: a Responses
/// relay can accept an image inside a function/custom tool result and still
/// omit it from the model's visual context.  Keeping the tool result and its
/// identifiers while replacing only its image parts with references, then
/// carrying the bytes in an adjacent user message, is the shape these relays
/// serve.  Consecutive tool results stay together; pending image messages
/// flush before the next non-output item.
pub(crate) fn with_responses_tool_output_images(items: &[Value]) -> (Vec<Value>, usize) {
    let mut rewritten = Vec::with_capacity(items.len());
    let mut pending_image_messages: Vec<Value> = Vec::new();
    let mut lifted_images = 0usize;
    for item in items {
        let kind = item.get("type").and_then(Value::as_str);
        if !matches!(
            kind,
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            rewritten.append(&mut pending_image_messages);
            rewritten.push(item.clone());
            continue;
        }
        let Some(output_parts) = item.get("output").and_then(Value::as_array) else {
            rewritten.push(item.clone());
            continue;
        };

        let mut updated_item = item.clone();
        let mut result_parts = Vec::with_capacity(output_parts.len());
        let mut image_content = Vec::new();
        let call_id_label = match updated_item.get("call_id") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Bool(true)) => "True".to_owned(),
            Some(Value::Bool(false)) => "False".to_owned(),
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Null) | None => "None".to_owned(),
            Some(other) => other.to_string(),
        };
        let mut image_number = 0usize;
        for part in output_parts {
            if part.get("type").and_then(Value::as_str) == Some("input_image") {
                image_number += 1;
                let reference = json!({
                    "type": "input_text",
                    "text": format!("Tool result {call_id_label}, image {image_number}."),
                });
                result_parts.push(reference.clone());
                image_content.push(reference);
                image_content.push(part.clone());
            } else {
                result_parts.push(part.clone());
            }
        }
        if image_number == 0 {
            rewritten.push(item.clone());
            continue;
        }

        updated_item["output"] = Value::Array(result_parts);
        rewritten.push(updated_item);
        pending_image_messages.push(json!({
            "type": "message",
            "role": "user",
            "content": image_content,
        }));
        lifted_images += image_number;
    }
    rewritten.append(&mut pending_image_messages);
    if lifted_images == 0 {
        (items.to_vec(), 0)
    } else {
        (rewritten, lifted_images)
    }
}

fn bridge_input(
    input: &Value,
    tools: &[Value],
    original_tools: &[Value],
    bridge_agent_messages: bool,
) -> (Value, BridgeInputStats) {
    let mut stats = BridgeInputStats::default();
    let Some(items) = input.as_array() else {
        return (input.clone(), stats);
    };
    let (mut declared_namespaces, declared_tools) = flat_declarations(tools);
    let (original_namespaces, _) = flat_declarations(original_tools);
    declared_namespaces.extend(original_namespaces);
    let mut out = Vec::new();
    let mut delegation_calls = HashSet::<String>::new();
    let mut closing_delegations = Vec::new();
    for item in items {
        let kind = item.get("type").and_then(Value::as_str);
        if bridge_agent_messages && kind == Some("agent_message") {
            let (converted, item_stats) = agent_message_as_user_message(item);
            stats.bridged_agent_messages += item_stats.converted;
            stats.dropped_agent_messages += item_stats.dropped_empty;
            stats.dropped_agent_message_parts += item_stats.dropped_encrypted_parts;
            if let Some(converted) = converted {
                out.push(converted);
            }
            continue;
        }
        if matches!(kind, Some("tool_search_call" | "tool_search_output")) {
            stats.dropped_tool_search += 1;
            continue;
        }
        if kind == Some("additional_tools") {
            stats.dropped_additional_tools += 1;
            continue;
        }
        if blank_assistant(item) {
            stats.dropped_blank_assistant_messages += 1;
            continue;
        }
        if kind == Some("function_call_output")
            && let Some(task) = delegation_task(item.get("output").unwrap_or(&Value::Null))
        {
            let call_id = item.get("call_id").unwrap_or(&Value::Null);
            if delegation_calls.contains(&python_string(call_id)) {
                closing_delegations.push(json!({
                    "type":"message",
                    "role":"user",
                    "content":[{"type":"input_text","text":task}]
                }));
                stats.lifted_delegation_tasks += 1;
            }
        }
        let mut item = item.clone();
        if matches!(kind, Some("function_call" | "custom_tool_call")) {
            if item.get("name").and_then(Value::as_str) == Some("create_thread") {
                let call_id = item
                    .get("call_id")
                    .filter(|value| delegation_truthy(value))
                    .or_else(|| item.get("id").filter(|value| delegation_truthy(value)));
                if let Some(call_id) = call_id {
                    delegation_calls.insert(python_string(call_id));
                }
            }
            let namespace_name = item
                .get("namespace")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let mut item_was_flattened = false;
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                let flat = flat_tool_name(
                    name,
                    (!namespace_name.is_empty()).then_some(namespace_name.as_str()),
                    &declared_namespaces,
                    &declared_tools,
                );
                if flat != name {
                    item["name"] = flat.into();
                    item_was_flattened = true;
                }
            }
            if !namespace_name.is_empty() && declared_namespaces.contains(&namespace_name) {
                item.as_object_mut().unwrap().remove("namespace");
                item_was_flattened = true;
            }
            if item_was_flattened {
                stats.flattened_namespace_calls += 1;
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("custom_tool_call")
            && item.get("input").is_some_and(Value::is_string)
        {
            if let Some(object) = item.as_object_mut() {
                let raw_input = object.remove("input").unwrap_or(Value::Null);
                object.insert("type".into(), "function_call".into());
                if object.contains_key("id") {
                    let normalized = responses_function_tool_item_id(
                        object.get("id").unwrap_or(&Value::Null),
                        false,
                    );
                    object.insert("id".into(), normalized);
                }
                let mut bridge_arguments = object
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                bridge_arguments.insert("input".into(), raw_input);
                let arguments = serde_json::to_string(&Value::Object(bridge_arguments))
                    .unwrap_or_else(|_| "{}".to_owned());
                object.insert("arguments".into(), Value::String(arguments));
            }
            stats.converted_custom_tool_calls += 1;
        } else if item.get("type").and_then(Value::as_str) == Some("custom_tool_call_output") {
            if let Some(object) = item.as_object_mut() {
                object.insert("type".into(), "function_call_output".into());
                if object.contains_key("id") {
                    let normalized = responses_function_tool_item_id(
                        object.get("id").unwrap_or(&Value::Null),
                        true,
                    );
                    object.insert("id".into(), normalized);
                }
            }
            stats.converted_custom_tool_outputs += 1;
        }
        out.push(item);
    }
    out.extend(closing_delegations);
    let (out, lifted_tool_output_images) = with_responses_tool_output_images(&out);
    stats.lifted_tool_output_images = lifted_tool_output_images;
    let (out, moved_tool_record_barriers) = with_contiguous_responses_chat_tool_records(&out);
    stats.moved_tool_record_barriers = moved_tool_record_barriers;
    if !stats.changed() {
        return (input.clone(), stats);
    }
    (Value::Array(out), stats)
}

fn delegation_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn python_string(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(value) => value.clone(),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_default_cache_respects_breakpoints_and_one_shot_requests() {
        let request = json!({
            "system":"x-anthropic-billing-header: cc_version=2; cc_is_subagent=true;",
            "messages":[{"role":"user","content":"hi"}]
        });
        let mut subagent = request.clone();
        mark_anthropic_cache_prefix(&mut subagent, Some("claude-cli/2"));
        assert_eq!(subagent, request);
        for extra in [
            json!({"cache_control":{"type":"ephemeral"}}),
            json!({"extra_body":{"tools":[{"name":"lookup","cache_control":{"type":"ephemeral"}}]}}),
            json!({"messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}),
        ] {
            let mut marked = request.clone();
            marked
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let before = marked.clone();
            mark_anthropic_cache_prefix(&mut marked, None);
            assert_eq!(marked, before);
        }
        let mut regular = request;
        regular["messages"][0]["content"] =
            json!([{"type":"text","text":"hi"},{"type":"redacted_thinking","data":"signed"}]);
        mark_anthropic_cache_prefix(&mut regular, None);
        assert_eq!(
            regular["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(
            regular["messages"][0]["content"][1]
                .get("cache_control")
                .is_none()
        );
    }

    #[test]
    fn cache_signal_breakpoints_follow_protocol_locations() {
        for body in [
            json!({"instructions":[{"type":"input_text","text":"hi","cache_control":{"type":"ephemeral"}}]}),
            json!({"input":[{"role":"user","content":[{"type":"input_text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}),
            json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"text","text":"ok","cache_control":{"type":"ephemeral"}}]}]}]}),
            json!({"tools":[{"type":"namespace","name":"functions","tools":[{"type":"function","name":"lookup","cache_control":{"type":"ephemeral"}}]}]}),
            json!({"messages":[{"role":"assistant","tool_calls":[{"type":"function","function":{"name":"lookup"},"prompt_cache_breakpoint":false}]}]}),
        ] {
            assert!(has_cache_breakpoints(&body));
        }
        for body in [
            json!({"cache_control":null,"prompt_cache_breakpoint":null}),
            json!({"tools":[{"name":"lookup","input_schema":{"properties":{"cache_control":{"type":"string"}}}}]}),
            json!({"tools":[{"type":"function","function":{"name":"lookup","parameters":{"cache_control":{"type":"ephemeral"}}}}]}),
            json!({"input":[{"type":"function_call","arguments":{"cache_control":{"type":"ephemeral"}}}]}),
            json!({"messages":[{"role":"assistant","content":[{"type":"tool_use","input":{"cache_control":{"type":"ephemeral"}}}]}]}),
            json!({"messages":[{"role":"user","content":[{"type":"text","text":"hi","metadata":{"cache_control":{"type":"ephemeral"}}}]}]}),
            json!({"messages":[{"role":"user","content":[{"type":"text","text":"hi","content":[{"cache_control":{"type":"ephemeral"}}]}]}]}),
            json!({"metadata":{"cache_control":{"type":"ephemeral"}}}),
        ] {
            assert!(!has_cache_breakpoints(&body));
        }
    }

    #[test]
    fn cache_signal_default_prefix_respects_explicit_wrapped_strategy() {
        for strategy in [
            json!({"prompt_cache_breakpoint":false}),
            json!({"litellm_params":{"cache_control":{"type":"ephemeral"}}}),
            json!({"litellm_params":{"extra_body":{"tools":[{"name":"lookup","prompt_cache_breakpoint":false}]}}}),
            json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"text","text":"ok","cache_control":{"type":"ephemeral"}}]}]}]}),
        ] {
            let mut body = json!({"system":"stable","messages":[{"role":"user","content":"hi"}]});
            body.as_object_mut()
                .unwrap()
                .extend(strategy.as_object().unwrap().clone());
            let before = body.clone();
            mark_anthropic_cache_prefix(&mut body, None);
            assert!(body == before);
        }
        let mut body = json!({"system":"stable","messages":[{"role":"user","content":"hi"}],
            "tools":[{"name":"lookup","input_schema":{"properties":{"cache_control":{"type":"string"}}}}],
            "metadata":{"cache_control":{"type":"ephemeral"}}
        });
        mark_anthropic_cache_prefix(&mut body, None);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn schema_sanitizes_empty_enum_and_ref_siblings() {
        let input = json!({"type":"object","properties":{"status":{"type":"string","enum":[]},"ref":{"$ref":"#/$defs/a","type":"string"}}});
        let value = function_parameters(Some(&input));
        assert_eq!(value["properties"]["status"], json!({"type":"string"}));
        assert_eq!(value["properties"]["ref"], json!({"$ref":"#/$defs/a"}));
        assert_eq!(value["required"], json!([]));
    }

    #[test]
    fn bridge_flattens_namespaces_and_converts_tool_search() {
        let mut body = json!({"tools":[
            {"type":"namespace","name":"functions","tools":[{"type":"function","name":"exec_command","parameters":{"type":"object"}}]},
            {"type":"tool_search"},
            {"type":"web_search"}
        ]});
        assert!(prepare_chat_bridge(&mut body));
        assert_eq!(body["tools"][0]["name"], "exec_command");
        assert_eq!(body["tools"][1]["name"], "tool_search");
        assert_eq!(body["tools"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn bridge_input_drops_search_items_and_keeps_discovered_tools_callable() {
        let mut body = json!({
            "tools":[{"type":"tool_search"}],
            "input":[
                {"type":"tool_search_output","tools":[{"type":"function","name":"deferred","parameters":{"type":"object"}}]},
                {"type":"message","role":"assistant","content":" "},
                {"role":"user","content":"hi"}
            ]
        });
        assert!(prepare_chat_bridge(&mut body));
        assert_eq!(body["tools"][0]["name"], "deferred");
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert!(body["instructions"].as_str().unwrap().contains("deferred"));
    }

    #[test]
    fn bridge_rewrites_additional_tools_and_namespaced_history() {
        let mut body = json!({
            "tools":[{"type":"namespace","name":"functions","tools":[{"type":"custom","name":"apply_patch"}]}],
            "input":[
                {"type":"additional_tools","tools":[{"type":"function","name":"extra","parameters":{"type":"object"}}]},
                {"type":"function_call","name":"functions__apply_patch","namespace":"functions","call_id":"c1","arguments":"{}"}
            ]
        });
        assert!(prepare_chat_bridge(&mut body));
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "extra")
        );
        assert_eq!(body["input"][0]["name"], "apply_patch");
        assert!(body["input"][0].get("namespace").is_none());
    }

    #[test]
    fn bridge_converts_custom_tool_history_and_reports_sanitized_stats() {
        let source = r#"text(await tools.exec_command({"cmd":"pwd"}));"#;
        let canonical = json!([
            {
                "type":"custom_tool_call",
                "id":"ctc_exec",
                "call_id":"call_exec",
                "name":"exec",
                "input":source,
                "status":"completed"
            },
            {
                "type":"custom_tool_call_output",
                "id":"ctco_exec",
                "call_id":"call_exec",
                "output":"ok"
            }
        ]);
        let (bridged, stats) = bridge_input(&canonical, &[], &[], true);
        assert_eq!(canonical[0]["type"], "custom_tool_call");
        assert_eq!(canonical[0]["id"], "ctc_exec");
        assert_eq!(bridged[0]["type"], "function_call");
        assert_eq!(bridged[0]["id"], "fc_exec");
        assert!(bridged[0].get("input").is_none());
        assert_eq!(
            serde_json::from_str::<Value>(bridged[0]["arguments"].as_str().unwrap()).unwrap(),
            json!({"input": source})
        );
        assert_eq!(bridged[1]["type"], "function_call_output");
        assert_eq!(bridged[1]["id"], "fco_exec");
        assert_eq!(bridged[1]["output"], "ok");
        assert_eq!(
            stats.to_value(),
            json!({
                "changed":true,
                "dropped_tool_search_items":0,
                "converted_custom_tool_calls":1,
                "converted_custom_tool_outputs":1
            })
        );

        let mut body = json!({"input": canonical});
        assert!(prepare_chat_bridge(&mut body));
        assert_eq!(
            body["litellm_metadata"][CHAT_BRIDGE_INPUT_SANITIZED_METADATA_KEY],
            stats.to_value()
        );
    }

    #[test]
    fn bridge_preserves_legacy_custom_tool_arguments_and_does_not_mutate_input() {
        let patch = "*** Begin Patch\n*** Update File: a.js\n*** End Patch";
        let source = "text(await tools.apply_patch(patch));";
        let canonical = json!([{
            "type":"custom_tool_call",
            "id":"ctc_exec_patch",
            "call_id":"call_exec_patch",
            "name":"exec",
            "input":source,
            "arguments":{"patch":patch},
            "status":"completed"
        }]);
        let (bridged, _) = bridge_input(&canonical, &[], &[], true);
        assert_eq!(
            serde_json::from_str::<Value>(bridged[0]["arguments"].as_str().unwrap()).unwrap(),
            json!({"patch": patch, "input": source})
        );
        assert_eq!(canonical[0]["arguments"], json!({"patch": patch}));
    }

    #[test]
    fn bridge_moves_barriers_after_a_complete_parallel_tool_group_only() {
        let canonical = json!([
            {"type":"function_call","id":"fc_first","call_id":"call_first","name":"view_image","arguments":"{}"},
            {"type":"function_call","id":"fc_second","call_id":"call_second","name":"view_image","arguments":"{}"},
            {"type":"function_call_output","id":"fco_first","call_id":"call_first","output":"first"},
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"resize notice"}]},
            {"type":"function_call_output","id":"fco_second","call_id":"call_second","output":"second"}
        ]);
        let (bridged, stats) = bridge_input(&canonical, &[], &[], true);
        let kinds: Vec<_> = bridged
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "function_call",
                "function_call",
                "function_call_output",
                "function_call_output",
                "message"
            ]
        );
        assert_eq!(bridged[3]["call_id"], "call_second");
        assert_eq!(bridged[4]["content"][0]["text"], "resize notice");
        assert_eq!(stats.moved_tool_record_barriers, 1);
        assert_eq!(
            stats.to_value(),
            json!({
                "changed":true,
                "dropped_tool_search_items":0,
                "moved_tool_record_barriers":1
            })
        );

        let incomplete = json!([
            {"type":"function_call","call_id":"call_first","name":"view_image","arguments":"{}"},
            {"type":"function_call","call_id":"call_second","name":"view_image","arguments":"{}"},
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"resize notice"}]},
            {"type":"function_call_output","call_id":"call_first","output":"first"}
        ]);
        let (unchanged, stats) = bridge_input(&incomplete, &[], &[], true);
        assert_eq!(unchanged, incomplete);
        assert!(!stats.changed());
        assert_eq!(
            stats.to_value(),
            json!({"changed": false, "dropped_tool_search_items": 0})
        );
    }

    #[test]
    fn bridge_converts_agent_messages_only_on_the_chat_bridge_path() {
        let input = json!([
            {
                "type":"agent_message",
                "id":"amsg_1",
                "content":[
                    {"type":"input_text","text":"Message Type: NEW_TASK\nPayload:\n"},
                    {"type":"encrypted_content","encrypted_content":"Run the digest test."}
                ]
            },
            {
                "type":"agent_message",
                "content":[{"type":"encrypted_content","encrypted_content":"gAAAAABopaque"}]
            }
        ]);
        let (bridged, stats) = bridge_input(&input, &[], &[], true);
        assert_eq!(bridged[0]["type"], "message");
        assert_eq!(bridged[0]["role"], "user");
        assert_eq!(bridged[0]["id"], "amsg_1");
        assert_eq!(bridged[0]["content"][1]["text"], "Run the digest test.");
        assert_eq!(bridged.as_array().unwrap().len(), 1);
        assert_eq!(stats.bridged_agent_messages, 1);
        assert_eq!(stats.dropped_agent_messages, 1);
        assert_eq!(stats.dropped_agent_message_parts, 1);
        assert_eq!(
            stats.to_value(),
            json!({
                "changed":true,
                "dropped_tool_search_items":0,
                "bridged_agent_messages":1,
                "dropped_agent_messages":1,
                "dropped_agent_message_encrypted_parts":1
            })
        );

        let (adapter_input, adapter_stats) = bridge_input(&input, &[], &[], false);
        assert_eq!(adapter_input, input);
        assert!(!adapter_stats.changed());
    }

    #[test]
    fn tool_adapter_records_its_own_input_sanitized_metadata() {
        let mut body = json!({
            "input":[{"type":"additional_tools","tools":[{"type":"function","name":"extra"}]}],
            "tools":[{"type":"custom","name":"apply_patch"}]
        });
        assert!(prepare_responses_tool_adapter(&mut body));
        assert_eq!(
            body["litellm_metadata"][TOOL_ADAPTER_INPUT_SANITIZED_METADATA_KEY],
            json!({
                "changed":true,
                "dropped_tool_search_items":0,
                "dropped_additional_tools_items":1
            })
        );
    }

    #[test]
    fn tool_output_images_are_lifted_into_adjacent_user_messages() {
        let input = vec![
            json!({
                "type":"function_call_output",
                "call_id":"call_a",
                "output":[
                    {"type":"input_text","text":"captured"},
                    {"type":"input_image","image_url":"data:image/png;base64,AA","detail":"high"}
                ]
            }),
            json!({
                "type":"custom_tool_call_output",
                "call_id":"call_b",
                "output":[{"type":"input_image","image_url":"data:image/png;base64,BB"}]
            }),
            json!({"type":"message","role":"user","content":"continue"}),
        ];
        let (rewritten, lifted) = with_responses_tool_output_images(&input);
        assert_eq!(lifted, 2);
        assert_eq!(rewritten.len(), 5, "{rewritten:#?}");
        assert_eq!(rewritten[0]["output"][0]["text"], "captured");
        assert_eq!(
            rewritten[0]["output"][1],
            json!({"type":"input_text","text":"Tool result call_a, image 1."})
        );
        assert_eq!(
            rewritten[1]["output"][0],
            json!({"type":"input_text","text":"Tool result call_b, image 1."})
        );
        assert_eq!(rewritten[2]["type"], "message");
        assert_eq!(rewritten[2]["role"], "user");
        assert_eq!(rewritten[2]["content"][0], rewritten[0]["output"][1]);
        assert_eq!(
            rewritten[2]["content"][1]["image_url"],
            "data:image/png;base64,AA"
        );
        assert_eq!(rewritten[3]["content"][0], rewritten[1]["output"][0]);
        assert_eq!(
            rewritten[3]["content"][1]["image_url"],
            "data:image/png;base64,BB"
        );
        assert_eq!(rewritten[4]["content"], "continue");
    }

    #[test]
    fn tool_output_image_lifting_flushes_barriers_and_handles_missing_call_id() {
        let input = vec![
            json!({
                "type":"function_call_output",
                "output":[{"type":"input_image","image_url":"data:first"}]
            }),
            json!({"type":"message","role":"user","content":"between"}),
            json!({
                "type":"function_call_output",
                "call_id":"next",
                "output":[{"type":"input_image","image_url":"data:second"}]
            }),
        ];
        let (rewritten, lifted) = with_responses_tool_output_images(&input);
        assert_eq!(lifted, 2);
        assert_eq!(rewritten.len(), 5, "{rewritten:#?}");
        assert_eq!(
            rewritten[0]["output"][0]["text"],
            "Tool result None, image 1."
        );
        assert_eq!(rewritten[1]["type"], "message");
        assert_eq!(rewritten[1]["role"], "user");
        assert_eq!(rewritten[1]["content"][1]["image_url"], "data:first");
        assert_eq!(rewritten[2]["content"], "between");
        assert_eq!(
            rewritten[3]["output"][0]["text"],
            "Tool result next, image 1."
        );
        assert_eq!(rewritten[4]["content"][1]["image_url"], "data:second");
        let (unchanged, none) = with_responses_tool_output_images(&[
            json!({"type":"function_call_output","call_id":"x","output":"plain"}),
        ]);
        assert_eq!(none, 0);
        assert_eq!(unchanged.len(), 1);
    }

    #[test]
    fn delegation_task_is_lifted_after_its_call_and_result() {
        let mut body = json!({
            "input":[
                {"type":"message","role":"user","content":"AGENTS.md"},
                {"type":"function_call","call_id":"call-created","name":"create_thread","arguments":"{}"},
                {"type":"function_call_output","call_id":"call-created","output":"<codex_delegation>\n  <source_thread_id>x</source_thread_id>\n  <input>GOAL: ship it</input>\n</codex_delegation>"}
            ]
        });
        assert!(prepare_chat_bridge(&mut body));
        let items = body["input"].as_array().unwrap();
        assert_eq!(items.last().unwrap()["role"], "user");
        assert_eq!(items.last().unwrap()["content"][0]["text"], "GOAL: ship it");
        assert_eq!(items.len(), 4);
    }

    #[test]
    fn responses_tool_adapter_keeps_hosted_search_and_flattens_client_tools() {
        let mut body = json!({
            "tools":[
                {"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"exec_command","parameters":{"type":"object"}},
                    {"type":"custom","name":"apply_patch"}
                ]},
                {"type":"web_search"}
            ],
            "input":[{"type":"function_call","name":"functions__exec_command","namespace":"functions","call_id":"c","arguments":"{}"}]
        });
        assert!(prepare_responses_tool_adapter(&mut body));
        assert_eq!(body["tools"].as_array().unwrap().len(), 3);
        assert_eq!(body["tools"][2]["type"], "web_search");
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["input"][0]["name"], "exec_command");
    }

    #[test]
    fn adapter_need_matches_explicit_and_codex_default_support() {
        let body = json!({"tools":[{"type":"namespace","name":"functions","tools":[]}]});
        let gateway = "gateway.example";
        assert!(needs_responses_tool_adapter(
            &body,
            &json!({}),
            true,
            gateway
        ));
        assert!(!needs_responses_tool_adapter(
            &body,
            &json!({}),
            false,
            gateway
        ));
        assert!(!needs_responses_tool_adapter(
            &body,
            &json!({}),
            true,
            "api.openai.com"
        ));
        assert!(needs_responses_tool_adapter(
            &body,
            &json!({}),
            true,
            "api.openai.com.example"
        ));
        assert!(needs_responses_tool_adapter(
            &body,
            &json!({"supports_responses_client_tools":false}),
            false,
            "api.openai.com"
        ));
        assert!(!needs_responses_tool_adapter(
            &body,
            &json!({"supports_responses_client_tools":true}),
            true,
            gateway
        ));
        assert!(!needs_responses_tool_adapter(
            &json!({"tools":[{"type":"function","name":"plain"}]}),
            &json!({}),
            true,
            gateway
        ));
    }

    #[test]
    fn responses_schema_and_forced_choice_error_classifiers_stay_narrow() {
        let schema = br#"{"error":{"code":"invalid_prompt","message":"Invalid Responses API request: invalid_union at tools.0.type"}}"#;
        assert!(is_responses_schema_unsupported(400, schema));
        assert!(is_responses_schema_unsupported(422, schema));
        assert!(!is_responses_schema_unsupported(500, schema));
        assert!(!is_responses_schema_unsupported(
            400,
            b"Invalid request: malformed input"
        ));
        assert!(!is_responses_schema_unsupported(
            400,
            b"Invalid Responses API request: invalid_type; content policy violation"
        ));
        assert!(is_responses_endpoint_not_found(
            404,
            b"{\"error\":\"Not Found\"}"
        ));
        assert!(!is_responses_endpoint_not_found(400, b"not found"));
        assert_eq!(
            responses_chat_bridge_retry_reason(404, b"{\"error\":\"Not Found\"}"),
            Some("responses_endpoint_not_found")
        );
        assert_eq!(
            responses_chat_bridge_retry_reason(400, schema),
            Some("responses_schema_unsupported")
        );
        assert_eq!(
            responses_chat_bridge_retry_reason(400, b"not a schema refusal"),
            None
        );
        let body = json!({"tools":[{"type":"namespace","name":"functions","tools":[]}]});
        assert!(!is_native_client_tools_unsupported(
            400,
            "请求参数组合无效".as_bytes(),
            &body
        ));
        assert!(is_native_client_tools_unsupported_after_forced_choice(
            400,
            "请求参数组合无效".as_bytes(),
            &body
        ));
        assert!(!is_native_client_tools_unsupported_after_forced_choice(
            500,
            "请求参数组合无效".as_bytes(),
            &body
        ));
        assert!(is_native_web_search_unsupported(
            400,
            b"invalid_request_error: unknown tool",
            true
        ));
        assert!(!is_native_web_search_unsupported(
            400,
            b"invalid_request_error: unknown tool",
            false
        ));
        assert!(!is_native_web_search_unsupported(
            400,
            b"web_search content policy violation",
            true
        ));
    }

    #[test]
    fn bridge_empty_response_and_retry_note_match_original_shapes() {
        assert!(response_is_effectively_empty(&json!({"output":[]})));
        assert!(response_is_effectively_empty(&json!({
            "output":[{"type":"message","content":[{"type":"output_text","text":"  \u{200b} "}]}]
        })));
        assert!(!response_is_effectively_empty(&json!({
            "output":[{"type":"message","content":[{"type":"output_text","text":"answer"}]}]
        })));
        assert!(!response_is_effectively_empty(&json!({
            "output":[{"type":"function_call","call_id":"c","name":"exec","arguments":"{}"}]
        })));
        assert!(response_is_effectively_empty(&json!({
            "output":[{"type":"message","content":[{"type":"refusal","refusal":"not allowed"}]}]
        })));
        assert!(!response_is_effectively_empty(
            &json!({"status":"completed"})
        ));
        let mut chat =
            json!({"messages":[{"role":"system","content":"base"},{"role":"user","content":"hi"}]});
        append_empty_retry_instruction(&mut chat);
        let text = chat["messages"][0]["content"].as_str().unwrap();
        assert!(text.starts_with("base\n\nResponses compatibility note:"));
        append_empty_retry_instruction(&mut chat);
        assert_eq!(
            chat["messages"][0]["content"]
                .as_str()
                .unwrap()
                .matches("previous bridged chat response was empty")
                .count(),
            1
        );
        let mut responses = json!({"instructions":"base"});
        append_empty_retry_instruction(&mut responses);
        assert!(
            responses["instructions"]
                .as_str()
                .unwrap()
                .contains("Do not return an empty message.")
        );
    }

    #[test]
    fn compaction_tool_surface_flattens_tools_without_rewriting_signed_input() {
        let signed = json!({"type":"message","role":"user","content":"signed-prefix"});
        let mut body = json!({
            "input":[
                {"type":"compaction_trigger"},
                signed.clone(),
                {"type":"additional_tools","tools":[{"type":"custom","name":"apply_patch"}]}
            ],
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"exec_command","parameters":{"type":"object"}}
            ]}]
        });
        assert!(prepare_responses_compaction_tool_surface(&mut body));
        assert_eq!(body["input"][1], signed);
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["tools"].as_array().unwrap()[0]["type"], "function");
        assert_eq!(body["tools"].as_array().unwrap()[0]["name"], "exec_command");
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "apply_patch")
        );
    }

    #[test]
    fn hosted_computer_blocks_chat_bridge_only_without_a_client_executor() {
        assert!(request_hosted_computer_blocks_chat_bridge(
            &json!({"tools":[{"type":"computer"}]})
        ));
        assert!(!request_hosted_computer_blocks_chat_bridge(
            &json!({"tools":[{"type":"function","name":"exec_command"}]})
        ));
        assert!(!request_hosted_computer_blocks_chat_bridge(&json!({
            "tools":[
                {"type":"computer"},
                {"type":"namespace","name":"mcp__computer_use"}
            ]
        })));
        assert!(!request_hosted_computer_blocks_chat_bridge(&json!({
            "input":[{"type":"additional_tools","tools":[{
                "type":"namespace","name":"mcp__cua_repl",
                "tools":[{"type":"function","name":"js"}]
            }]}],
            "tools":[{"type":"computer"}]
        })));
        assert!(request_hosted_computer_blocks_chat_bridge(&json!({
            "input":[{"type":"additional_tools","tools":[{"type":"computer"}]}]
        })));
    }

    #[test]
    fn hosted_computer_refusal_and_unavailable_response_match_original() {
        let body = json!({"model":"Demo","tools":[{"type":"computer"}]});
        assert!(is_native_hosted_computer_unsupported(
            400,
            b"Invalid Responses API request: invalid_union computer tool unsupported",
            &body
        ));
        assert!(!is_native_hosted_computer_unsupported(
            400,
            b"computer content policy violation",
            &body
        ));
        assert!(!is_native_hosted_computer_unsupported(
            500,
            b"unsupported computer tool",
            &body
        ));
        let payload = hosted_computer_unavailable_payload(&body);
        assert_eq!(
            payload["output_text"],
            "hosted computer use is unavailable for this route."
        );
        assert_eq!(payload["status"], "completed");
        assert_eq!(payload["usage"]["total_tokens"], 0);
        assert_eq!(payload["output"][0]["content"][0]["type"], "output_text");
    }

    #[test]
    fn route_trace_tool_summaries_follow_the_original_bounds_and_order() {
        let tools = json!([
            {"type":"function","function":{"name":"direct"}},
            {"type":"namespace","name":"functions","tools":[
                {"type":"custom","name":"apply_patch"},
                {"type":"namespace","name":"nested","tools":[
                    {"type":"function","name":"deep"}
                ]}
            ]},
            {"type":"namespace","name":"functions"},
            {"type":"custom","name":""},
            42
        ]);
        assert_eq!(
            trace_tool_types(&tools),
            vec![
                "function".to_owned(),
                "namespace".to_owned(),
                "custom".to_owned()
            ]
        );
        assert_eq!(
            trace_tool_names(&tools),
            vec![
                "direct".to_owned(),
                "functions".to_owned(),
                "apply_patch".to_owned(),
                "nested".to_owned(),
                "deep".to_owned(),
            ]
        );
        assert!(trace_tool_types(&json!({})).is_empty());
        assert!(trace_tool_names(&json!("not-a-list")).is_empty());
    }

    #[test]
    fn function_tool_schema_compat_retry_drops_only_explicit_false_strict() {
        let body = json!({
            "tools": [
                {"type":"function","name":"loose","strict":false,"parameters":{"type":"object","properties":{}}},
                {"type":"function","name":"strict","strict":true,"parameters":{"type":"object"}},
                {"type":"function","function":{"name":"nested","strict":false,"parameters":{"type":"object"}}},
                {"type":"function","name":"kept","parameters":{"type":"object"}}
            ]
        });
        let retried = function_tool_schema_compat_retry_body(&body).expect("retry body");
        assert!(retried["tools"][0].get("strict").is_none());
        assert_eq!(retried["tools"][1]["strict"], true);
        assert!(retried["tools"][2]["function"].get("strict").is_none());
        assert!(retried["tools"][3].get("strict").is_none());
        assert_eq!(
            retried["litellm_metadata"][FUNCTION_TOOL_SCHEMA_COMPAT_RETRY_METADATA_KEY],
            true
        );
        assert_eq!(body["tools"][0]["strict"], false);
        assert!(function_tool_schema_compat_retry_body(&retried).is_none());
        assert!(
            function_tool_schema_compat_retry_body(
                &json!({"tools": [{"type":"function","name":"x"}]})
            )
            .is_none()
        );
        assert!(function_tool_schema_compat_retry_body(&json!({"tools": "not-a-list"})).is_none());
    }

    #[test]
    fn function_tool_schema_compat_error_classifier_matches_original_markers() {
        for text in [
            "请求参数组合无效",
            "参数组合无效",
            "invalid parameter combination",
            "invalid parameters combination",
            "invalid combination of parameters",
            "invalid schema",
            "schema validation",
            "schema is invalid",
        ] {
            assert!(is_function_tool_schema_compat_error(400, text.as_bytes()));
            assert!(is_function_tool_schema_compat_error(422, text.as_bytes()));
        }
        assert!(!is_function_tool_schema_compat_error(
            500,
            b"invalid schema"
        ));
        assert!(!is_function_tool_schema_compat_error(
            400,
            b"something else"
        ));
        assert!(!is_function_tool_schema_compat_error(400, b""));
    }

    #[test]
    fn hosted_tool_plan_matches_original_discovery_order_and_flags() {
        let provider_native = json!({"tools": [{"type": "openrouter:web_search"}]});
        assert!(!has_hosted_web_search(&provider_native));
        let native_plan = responses_hosted_tool_plan(Some(&provider_native), None);
        assert!(!native_plan.hosted_web_search);
        assert_eq!(native_plan.passthrough_tools.len(), 1);

        let request = json!({
            "web_search_options": {},
            "tools": [
                {"type": "namespace", "name": " functions ", "tools": [
                    {"type": "function", "function": {"name": " exec_command "}},
                    {"type": "custom", "name": "apply_patch"},
                    {"type": "function", "name": "plain"}
                ]},
                {"type": "tool_search"},
                {"type": "function", "function": {"name": "top_fn"}},
                {"type": "custom", "name": " top_custom "},
                {"type": "web_search_preview"}
            ],
            "input": [
                {"type": "additional_tools", "tools": [
                    {"type": "web_search"},
                    {"type": "computer"},
                    {"type": "namespace", "name": "extra", "tools": [
                        {"type": "function", "name": "extra_fn"}
                    ]},
                    {"type": "function", "function": {"name": "extra_top"}}
                ]},
                {"type": "message", "role": "user", "content": [
                    {"type": "tool_search_output", "tools": [
                        {"type": "function", "function": {"name": "discovered_fn"}},
                        {"type": "custom", "name": "discovered_custom"}
                    ]}
                ]}
            ]
        });
        let plan = responses_hosted_tool_plan(Some(&request), None);
        assert!(plan.hosted_web_search);
        assert!(plan.hosted_web_search_preview);
        assert!(plan.hosted_computer);
        assert_eq!(plan.client_namespaces, ["functions", "extra"]);
        assert_eq!(
            plan.client_functions,
            [
                "exec_command",
                "apply_patch",
                "plain",
                "tool_search",
                "top_fn",
                "top_custom",
                "discovered_fn",
                "discovered_custom",
                "extra_fn",
                "extra_top",
            ]
        );
        let passthrough_types: Vec<_> = plan
            .passthrough_tools
            .iter()
            .map(|tool| tool.get("type").and_then(Value::as_str).unwrap_or_default())
            .collect();
        assert_eq!(
            passthrough_types,
            [
                "namespace",
                "tool_search",
                "function",
                "custom",
                "function",
                "custom",
                "namespace",
                "function",
            ]
        );
        assert!(has_hosted_web_search(&json!({"web_search_options": {}})));
        assert!(!has_hosted_web_search(
            &json!({"tools": [{"type": "function"}]})
        ));
    }

    #[test]
    fn hosted_tool_plan_unions_inner_and_outer_requests() {
        let inner = json!({"web_search_options": {}});
        let outer = json!({
            "tools": [
                {"type": "web_search_preview"},
                {"type": "computer"},
                {"type": "function", "name": " outer_fn "}
            ]
        });
        let plan = responses_hosted_tool_plan(Some(&inner), Some(&outer));
        assert!(plan.hosted_web_search);
        assert!(plan.hosted_web_search_preview);
        assert!(plan.hosted_computer);
        assert_eq!(plan.client_functions, ["outer_fn"]);
        assert_eq!(plan.passthrough_tools.len(), 1);
    }

    #[test]
    fn native_client_tool_passthrough_lifts_additional_tools_and_flattens_compaction() {
        let body = json!({
            "api_base": "https://gateway.example/v1",
            "input": [
                {"type":"additional_tools","tools":[
                    {"type":"function","name":"exec","parameters":{"type":"object"}},
                    {"type":"namespace","name":"collab","tools":[{"type":"function","name":"list_agents"}]}
                ]},
                {"role":"user","content":"hi"}
            ],
            "extra_body": {"keep": true}
        });
        let lifted = prepare_responses_native_client_tool_passthrough(
            &body,
            "gateway.example",
            &json!({}),
            false,
            false,
        )
        .unwrap();
        assert!(
            lifted["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "additional_tools")
        );
        assert_eq!(lifted["tools"].as_array().unwrap().len(), 2);
        assert_eq!(lifted["extra_body"]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(lifted["extra_body"]["keep"], true);
        assert!(
            lifted["litellm_metadata"]["responses_native_client_tool_passthrough"]["lifted_additional_tools_items"]
                == 1
        );
        // Original updates the lifted-items tally once on a namespace-bearing
        // re-pass, then returns None on the next pass.
        let second = prepare_responses_native_client_tool_passthrough(
            &lifted,
            "gateway.example",
            &json!({}),
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            second["litellm_metadata"]["responses_native_client_tool_passthrough"]["lifted_additional_tools_items"],
            0
        );
        assert!(
            prepare_responses_native_client_tool_passthrough(
                &second,
                "gateway.example",
                &json!({}),
                false,
                false,
            )
            .is_none()
        );

        // support=true keeps native additional_tools untouched.
        assert!(
            prepare_responses_native_client_tool_passthrough(
                &body,
                "gateway.example",
                &json!({"supports_responses_client_tools": true}),
                false,
                false,
            )
            .is_none()
        );

        // Direct OpenAI and support=false non-compaction do not lift.
        assert!(
            prepare_responses_native_client_tool_passthrough(
                &body,
                "api.openai.com",
                &json!({}),
                false,
                false,
            )
            .is_none()
        );
        assert!(
            prepare_responses_native_client_tool_passthrough(
                &body,
                "gateway.example",
                &json!({"supports_responses_client_tools": false}),
                false,
                false,
            )
            .is_none()
        );

        let compaction = json!({
            "input": [{"type":"compaction_trigger"}, {"role":"user","content":"signed"}],
            "tools": [
                {"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"exec_command","x-young-router-responses-namespace":"old"}
                ]},
                {"type":"custom","name":"apply_patch"}
            ],
            "tool_choice": {"type":"function","name":"exec_command"}
        });
        let compacted = prepare_responses_native_client_tool_passthrough(
            &compaction,
            "gateway.example",
            &json!({}),
            true,
            false,
        )
        .unwrap();
        assert_eq!(compacted["input"], compaction["input"]);
        assert_eq!(compacted["tools"][0]["type"], "function");
        assert_eq!(compacted["tools"][1]["type"], "custom");
        for tool in compacted["tools"].as_array().unwrap() {
            assert!(tool.get("x-young-router-responses-namespace").is_none());
        }
        assert_eq!(compacted["extra_body"]["tools"], compacted["tools"]);
        assert_eq!(
            compacted["tool_choice"],
            json!({"type":"function","name":"exec_command"})
        );
    }

    #[test]
    fn chat_bridge_syncs_extra_body_tools_and_drops_native_passthrough_metadata() {
        let mut body = json!({
            "input": "hi",
            "tools": [{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"list_agents"}
            ]}],
            "client_metadata": {"thread_id": "t1"},
            "extra_body": {"tools": [{"type":"namespace","name":"functions"}], "client_metadata": {"thread_id": "t1"}}
        });
        assert!(prepare_chat_bridge(&mut body));
        assert_eq!(body["extra_body"]["tools"], body["tools"]);
        assert!(body["extra_body"].get("client_metadata").is_none());
    }

    #[test]
    fn tool_adapter_records_mode_metadata_and_preserves_hosted_tool_choice() {
        let mut preemptive = json!({
            "input":"use tools",
            "tools":[
                {"type":"web_search"},
                {"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"list_agents"}]},
                {"type":"custom","name":"apply_patch"},
                {"type":"tool_search"}
            ],
            "tool_choice":{"type":"web_search"},
            "defer_loading":true
        });
        assert!(prepare_responses_tool_adapter_with_mode(
            &mut preemptive,
            ResponsesToolAdapterMode::Preemptive
        ));
        assert_eq!(preemptive["parallel_tool_calls"], false);
        assert_eq!(preemptive["tool_choice"], json!({"type":"web_search"}));
        let metadata = &preemptive["litellm_metadata"];
        assert_eq!(metadata["responses_tool_adapter_attempted"], true);
        assert_eq!(metadata["responses_tool_adapter_preemptive"], true);
        assert_eq!(
            metadata["responses_tool_adapter_preemptive_reason"],
            "client_tools_need_responses_tool_adapter"
        );
        assert_eq!(
            metadata["responses_tool_adapter_parallel_tool_calls_defaulted"],
            false
        );
        assert_eq!(
            metadata["responses_tool_adapter_tool_sanitized"]["bridged_custom_tools"],
            1
        );
        assert_eq!(
            metadata["responses_tool_adapter_tool_sanitized"]["bridged_namespace_tools"],
            1
        );
        assert_eq!(
            metadata["responses_tool_adapter_tool_sanitized"]["bridged_tool_search_tools"],
            1
        );
        assert_eq!(
            metadata["responses_tool_adapter_tool_sanitized"]["dropped_web_search_tools"],
            0
        );
        for tool in preemptive["tools"].as_array().unwrap() {
            assert!(tool.get("defer_loading").is_none(), "{tool}");
        }

        let mut fallback = json!({
            "input":[
                {"type":"additional_tools","tools":[{"type":"function","name":"extra_fn"}]}
            ],
            "tools":[{"type":"custom","name":"apply_patch"}]
        });
        assert!(prepare_responses_tool_adapter_with_mode(
            &mut fallback,
            ResponsesToolAdapterMode::Fallback { native_error: true }
        ));
        let metadata = &fallback["litellm_metadata"];
        assert_eq!(metadata["responses_tool_adapter_attempted"], true);
        assert_eq!(
            metadata["responses_tool_adapter_fallback_reason"],
            "native_client_tools_unsupported"
        );
        assert_eq!(
            metadata["responses_tool_adapter_native_error_fallback"],
            true
        );
        assert_eq!(
            metadata["responses_tool_adapter_additional_tools"],
            json!({"item_count":1,"tool_count":1})
        );
        assert!(metadata.get("responses_tool_adapter_preemptive").is_none());

        let mut relaxed = json!({
            "input":"hi",
            "tools":[{"type":"custom","name":"apply_patch"}],
            "tool_choice":"required",
            "litellm_metadata":{"_young_router_protocol_fallback_relax_tool_choice":true}
        });
        assert!(prepare_responses_tool_adapter(&mut relaxed));
        assert_eq!(relaxed["tool_choice"], "auto");
        assert_eq!(
            relaxed["litellm_metadata"]["responses_tool_adapter_relaxed_forced_tool_choice"],
            true
        );
    }

    #[test]
    fn compaction_tool_surface_records_adapter_metadata_and_strips_defer_loading() {
        let mut body = json!({
            "input":[
                {"type":"message","role":"user","content":"compact"},
                {"type":"additional_tools","tools":[{"type":"function","name":"extra_fn","defer_loading":true}]}
            ],
            "tools":[{"type":"namespace","name":"functions","tools":[{"type":"function","name":"keep_fn","defer_loading":true}]}]
        });
        assert!(prepare_responses_compaction_tool_surface(&mut body));
        let metadata = &body["litellm_metadata"];
        assert_eq!(metadata["responses_tool_adapter_attempted"], true);
        assert_eq!(
            metadata["responses_tool_adapter_fallback_reason"],
            "native_namespaced_custom_tools_unsupported"
        );
        assert_eq!(
            metadata["responses_tool_adapter_tool_sanitized"]["changed"],
            true
        );
        for tool in body["tools"].as_array().unwrap() {
            assert!(tool.get("defer_loading").is_none(), "{tool}");
        }
        assert!(body["input"].to_string().contains("compact"));
    }

    #[test]
    fn bridge_sanitize_stats_match_original_keys_and_counts() {
        let mut body = json!({
            "model": "balanced-chat",
            "input": [
                {"type":"additional_tools","tools":[{"type":"custom","name":"apply_patch","description":"patch"}]},
                {"type":"tool_search_output","tools":[{"type":"namespace","name":"multi_agent_v2","tools":[
                    {"type":"function","name":"spawn_agent","parameters":{"type":"object"}},
                    {"type":"function","name":"wait_agent","parameters":{"type":"object"}}
                ]}]}
            ],
            "tools": [
                {"type":"namespace","name":"multi_agent_v2","tools":[
                    {"type":"function","name":"spawn_agent","parameters":{"type":"object"}},
                    {"type":"function","name":"wait_agent","parameters":{"type":"object"}}
                ]},
                {"type":"web_search"},
                {"type":"tool_search"},
                {"type":"function"},
                {"type":"function","name":"web_search","parameters":{"type":"object"}},
                {"type":"unsupported_hosted","defer_loading":true},
                {"type":"function","name":"empty_enum_fn","parameters":{"type":"object","properties":{"s":{"type":"string","enum":[]}}}}
            ]
        });
        let original_model = body["model"].clone();
        assert!(prepare_chat_bridge(&mut body));
        assert_eq!(body["model"], original_model);
        let metadata = body["litellm_metadata"].as_object().unwrap();
        assert_eq!(
            metadata["responses_chat_bridge_original_model_group"],
            json!("balanced-chat")
        );
        assert_eq!(
            metadata["responses_chat_bridge_additional_tools"],
            json!({"item_count": 1, "tool_count": 1})
        );
        let stats = &metadata["responses_chat_bridge_tool_sanitized"];
        assert_eq!(stats["dropped_web_search_tools"], json!(1));
        assert!(
            stats["dropped_types"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == "web_search")
        );
        assert!(
            stats["dropped_types"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == "unsupported_hosted")
        );
        assert_eq!(stats["invalid_function_tools"], json!(1));
        assert_eq!(stats["suppressed_tool_search_tools"], json!(1));
        assert_eq!(stats["bridged_custom_tools"], json!(1));
        assert_eq!(stats["bridged_namespace_tools"], json!(2));
        assert_eq!(stats["dropped_defer_loading_tools"], json!(0));
        let names: Vec<&str> = stats["kept_tool_names"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            names,
            vec![
                "spawn_agent",
                "wait_agent",
                "web_search",
                "empty_enum_fn",
                "apply_patch"
            ],
            "kept names follow insertion order without duplicates: {names:?}"
        );

        // Tool adapter keeps hosted web_search and remembers the original model group.
        let mut adapter = json!({
            "model": "balanced-chat",
            "input": "go",
            "tools": [{"type":"namespace","name":"functions","tools":[{"type":"function","name":"f","parameters":{"type":"object"}}]}, {"type":"web_search"}]
        });
        let source = adapter.clone();
        remember_bridge_model_group_from(&mut adapter, &source);
        assert!(prepare_responses_tool_adapter_with_mode(
            &mut adapter,
            ResponsesToolAdapterMode::Preemptive
        ));
        let adapter_meta = adapter["litellm_metadata"].as_object().unwrap();
        assert_eq!(
            adapter_meta["responses_chat_bridge_original_model_group"],
            json!("balanced-chat")
        );
        let adapter_stats = &adapter_meta["responses_tool_adapter_tool_sanitized"];
        assert_eq!(adapter_stats["dropped_web_search_tools"], json!(0));

        // keep limit: 50 distinct names are bounded to 40.
        let many: Vec<Value> = (0..50)
            .map(|i| json!({"type":"function","name":format!("fn_{i}")}))
            .collect();
        assert_eq!(trace_kept_tool_names(&many).len(), 40);
    }

    fn anthropic_surface_request(tools: Value) -> Value {
        json!({
            "call_type": "aresponses",
            "model": "declared-surface-model",
            "input": "Search for local produce",
            "stream": true,
            "_young_router_upstream_url_surface": "anthropic",
            "tools": tools,
            "model_info": {
                "id": "declared-surface",
                "model_group": "declared-surface-model",
                "upstream_url_surface": "anthropic",
                "upstream_protocol_mode": "fixed"
            }
        })
    }

    #[test]
    fn anthropic_bridge_declares_provider_search_and_respects_name_taken() {
        let web_ns = json!([{
            "type": "namespace", "name": "web",
            "tools": [{"type": "function", "name": "run", "parameters": {"type": "object"}}]
        }]);
        let mut bridged = anthropic_surface_request(web_ns);
        assert!(prepare_chat_bridge(&mut bridged));
        assert_eq!(
            bridged["web_search_options"],
            json!({"search_context_size": "medium"})
        );
        assert_eq!(
            bridged["litellm_metadata"]["web_search_provider_declared"],
            true
        );

        let mut chat_surface = anthropic_surface_request(json!([{"type":"web_search"}]));
        chat_surface["_young_router_upstream_url_surface"] = json!("openai/chat");
        chat_surface["model_info"]["upstream_url_surface"] = json!("openai/chat");
        assert!(prepare_chat_bridge(&mut chat_surface));
        assert!(chat_surface.get("web_search_options").is_none());

        let mut no_search = anthropic_surface_request(json!([]));
        no_search["input"] = json!("Say hello.");
        let _ = prepare_chat_bridge(&mut no_search);
        assert!(no_search.get("web_search_options").is_none());

        let hosted = anthropic_surface_request(json!([{"type": "web_search"}]));
        let mut hosted_bridged = hosted;
        assert!(prepare_chat_bridge(&mut hosted_bridged));
        assert_eq!(
            hosted_bridged["web_search_options"],
            json!({"search_context_size": "medium"})
        );

        for pi_tool in [
            json!({"type": "function", "name": "web_search", "description": "Search", "parameters": {"type": "object"}}),
            json!({"type": "function", "function": {"name": "web_search", "parameters": {"type": "object"}}}),
        ] {
            let mut conflicted = anthropic_surface_request(json!([pi_tool]));
            assert!(prepare_chat_bridge(&mut conflicted));
            assert!(
                conflicted.get("web_search_options").is_none(),
                "{conflicted}"
            );
            assert_eq!(
                conflicted["litellm_metadata"]["web_search_provider_declined"],
                json!("tool_name_taken")
            );
        }

        let mut fetch_only = anthropic_surface_request(json!([
            {"type": "function", "name": "fetch_content", "parameters": {"type": "object"}}
        ]));
        assert!(prepare_chat_bridge(&mut fetch_only));
        assert_eq!(
            fetch_only["web_search_options"],
            json!({"search_context_size": "medium"})
        );

        // Explicit web_search_options is left untouched.
        let mut existing = anthropic_surface_request(json!([{"type": "web_search"}]));
        existing["web_search_options"] = json!({"search_context_size": "high"});
        with_responses_chat_bridge_provider_search(&mut existing);
        assert_eq!(
            existing["web_search_options"],
            json!({"search_context_size": "high"})
        );
    }

    #[test]
    fn web_search_options_maps_to_anthropic_server_tool_without_duplicates() {
        let body = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "web_search_options": {
                "search_context_size": "medium",
                "user_location": {"approximate": {"city": "Suzhou", "country": "CN", "ignored": true}}
            },
            "tools": [{"type": "function", "name": "other", "input_schema": {"type": "object"}}]
        });
        let lifted = lift_web_search_options_for_anthropic(&body).unwrap();
        assert!(lifted.get("web_search_options").is_none());
        let tools = lifted["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[1]["type"], "web_search_20250305");
        assert_eq!(tools[1]["name"], "web_search");
        assert_eq!(tools[1]["max_uses"], 5);
        assert_eq!(
            tools[1]["user_location"],
            json!({"type": "approximate", "city": "Suzhou", "country": "CN"})
        );

        let conflicted = json!({
            "tools": [{"type": "function", "name": "web_search", "input_schema": {}}],
            "web_search_options": {"search_context_size": "low"}
        });
        let kept = lift_web_search_options_for_anthropic(&conflicted).unwrap();
        assert_eq!(kept["tools"].as_array().unwrap().len(), 1);
        assert!(lift_web_search_options_for_anthropic(&json!({"tools": []})).is_none());
    }

    #[test]
    fn chat_bridge_records_relaxed_forced_tool_choice_metadata() {
        let mut body = json!({
            "input": [{"role": "user", "content": "go"}],
            "tools": [{
                "type": "namespace",
                "name": "functions",
                "tools": [{
                    "type": "function",
                    "name": "exec_command",
                    "parameters": {"type": "object"}
                }]
            }],
            "tool_choice": {"type": "function", "name": "exec_command"},
            "_young_router_protocol_fallback_relax_tool_choice": true
        });
        assert!(prepare_chat_bridge(&mut body));
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(
            body["litellm_metadata"]["responses_chat_bridge_relaxed_forced_tool_choice"],
            true
        );
    }

    #[test]
    fn minimax_input_shape_rejection_retries_the_same_route_over_chat() {
        let body = br#"{"error":{"message":"Invalid request: input is neither string nor array of items: Mismatch type string with value \"at index 2116007: mismatched type with value\\n\\n\\tlessly continue the work.\\n\"}]}]"}}"#;
        assert!(is_responses_input_shape_unsupported(400, body));
        assert_eq!(
            responses_chat_bridge_retry_reason(400, body),
            Some("responses_schema_unsupported")
        );
        assert!(!is_responses_input_shape_unsupported(500, body));
    }
}
