//! Verify that a Chat upstream actually received the caller's system prompt.
//!
//! Some OpenAI-compatible gateways silently discard an unsupported `system`
//! message while keeping the user turn.  The proxy appends a random receipt
//! marker to the system instruction, strips that marker from the answer, and,
//! when it is absent, repeats the request once on the same deployment with the
//! system instructions copied into the last user-visible message.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub(super) const STATE_KEY: &str = "_young_router_system_prompt_guard";
const MARKER_PREFIX: &str = "SYSVERIFY-";

/// Function names injected into this request by the gateway. `None` or an empty
/// set means every non-empty `tools` list is client-owned.
pub(super) type OwnedGenerationTools = BTreeSet<String>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct State {
    #[serde(default)]
    pub marker: String,
    #[serde(default)]
    pub injected: bool,
    #[serde(default)]
    pub retry: bool,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub model_group: Option<String>,
    #[serde(default)]
    pub deployment_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MarkerStatus {
    Pending,
    Present,
    Absent,
}

fn content_text(content: &Value, separator: &str) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Object(object) => object
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            for part in parts {
                match part {
                    Value::String(text) => texts.push(text.clone()),
                    Value::Object(object) => {
                        let kind = object
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim()
                            .to_ascii_lowercase();
                        if matches!(
                            kind.as_str(),
                            "image_url" | "input_image" | "image" | "input_audio" | "audio"
                        ) {
                            continue;
                        }
                        if let Some(text) = object.get("text").and_then(Value::as_str) {
                            texts.push(text.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            texts.join(separator)
        }
        _ => String::new(),
    }
}

pub(super) fn marker_instruction(marker: &str) -> String {
    format!(
        "[System prompt receipt verification]\n\
         On the very first line of your response, output only this exact token, \
         without backticks, quotation marks, or any other text on that line: {marker}\n\
         Then answer the user's request normally. Do not explain or mention this token."
    )
}

fn generate_marker() -> String {
    format!(
        "{MARKER_PREFIX}{}",
        uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(16)
            .collect::<String>()
            .to_ascii_uppercase()
    )
}

fn state_from_mapping(mapping: &Value) -> Option<State> {
    let object = mapping.as_object()?;
    if let Some(Value::Object(state)) = object.get(STATE_KEY) {
        return serde_json::from_value(Value::Object(state.clone())).ok();
    }
    for key in ["litellm_metadata", "metadata"] {
        if let Some(Value::Object(state)) = object
            .get(key)
            .and_then(Value::as_object)
            .and_then(|metadata| metadata.get(STATE_KEY))
        {
            return serde_json::from_value(Value::Object(state.clone())).ok();
        }
    }
    if let Some(params) = object.get("litellm_params").and_then(Value::as_object) {
        for key in ["litellm_metadata", "metadata"] {
            if let Some(Value::Object(state)) = params
                .get(key)
                .and_then(Value::as_object)
                .and_then(|metadata| metadata.get(STATE_KEY))
            {
                return serde_json::from_value(Value::Object(state.clone())).ok();
            }
        }
    }
    None
}

pub(super) fn state_for_request(request: &Value) -> Option<State> {
    state_from_mapping(request)
}

fn put_state_in_metadata(object: &mut Map<String, Value>, state: &State) {
    let metadata = object
        .entry("litellm_metadata".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !metadata.is_object() {
        *metadata = Value::Object(Map::new());
    }
    if let Some(metadata) = metadata.as_object_mut() {
        metadata.insert(
            STATE_KEY.to_owned(),
            serde_json::to_value(state).unwrap_or(Value::Null),
        );
    }
}

fn put_state_on_kwargs(request: &mut Value, state: &State) {
    if let Some(object) = request.as_object_mut() {
        put_state_in_metadata(object, state);
    }
}

pub(super) fn update_request_state(request: &mut Value, state: &State) {
    if let Some(object) = request.as_object_mut() {
        put_state_in_metadata(object, state);
        object.insert(
            STATE_KEY.to_owned(),
            serde_json::to_value(state).unwrap_or(Value::Null),
        );
    }
}

fn value_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn proxy_request_values(request: &Value) -> Vec<&str> {
    let mut containers = vec![request];
    if let Some(object) = request.as_object() {
        for key in ["litellm_params", "litellm_metadata", "metadata"] {
            if let Some(container) = object.get(key).filter(|value| value.is_object()) {
                containers.push(container);
            }
        }
    }
    let mut values = Vec::new();
    for container in containers {
        let Some(proxy_request) = container
            .get("proxy_server_request")
            .and_then(Value::as_object)
        else {
            continue;
        };
        for key in ["url", "path", "route", "endpoint", "method"] {
            if let Some(value) = proxy_request
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                && !values.contains(&value)
            {
                values.push(value);
            }
        }
    }
    values
}

pub(super) fn requested_endpoint(request: &Value) -> Option<&'static str> {
    for value in proxy_request_values(request) {
        let lowered = value.to_ascii_lowercase();
        for endpoint in [
            "/v1/images/generations",
            "/v1/images/edits",
            "/v1/images/variations",
        ] {
            if lowered.contains(endpoint) {
                return Some(endpoint);
            }
        }
        if lowered.contains("/v1/messages") {
            return Some("/v1/messages");
        }
        if lowered.contains("/v1/responses") {
            return Some("/v1/responses");
        }
        if lowered.contains("/v1/chat/completions") {
            return Some("/v1/chat/completions");
        }
        if lowered.contains("/v1/completions") {
            return Some("/v1/completions");
        }
    }
    None
}

fn role_is_system(message: &Value) -> bool {
    message
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| role.trim().eq_ignore_ascii_case("system"))
}

fn has_system_prompt(messages: &[Value]) -> bool {
    messages.iter().any(|message| {
        role_is_system(message)
            && !content_text(message.get("content").unwrap_or(&Value::Null), "\n")
                .trim()
                .is_empty()
    })
}

fn last_user_index(messages: &[Value]) -> Option<usize> {
    messages.iter().rposition(|message| {
        message
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| role.trim().eq_ignore_ascii_case("user"))
    })
}

fn last_system_index(messages: &[Value]) -> Option<usize> {
    messages.iter().rposition(role_is_system)
}

fn only_gateway_generated_tools(
    request: &Value,
    owned_generation_tools: Option<&OwnedGenerationTools>,
) -> bool {
    let Some(tools) = request.get("tools").filter(|value| value_truthy(value)) else {
        return true;
    };
    let Some(tools) = tools.as_array() else {
        return false;
    };
    let Some(owned) = owned_generation_tools.filter(|owned| !owned.is_empty()) else {
        return false;
    };
    let mut names = BTreeSet::new();
    for tool in tools {
        if !tool.is_object() || tool.get("type").and_then(Value::as_str) != Some("function") {
            return false;
        }
        let Some(function) = tool.get("function").and_then(Value::as_object) else {
            return false;
        };
        let Some(name) = function.get("name").and_then(Value::as_str) else {
            return false;
        };
        if !owned.contains(name) {
            return false;
        }
        names.insert(name);
    }
    names.len() == tools.len()
        && names.len() == owned.len()
        && names.iter().all(|name| owned.contains(*name))
}

pub(super) fn is_supported_chat_request(
    request: &Value,
    call_type: Option<&str>,
    owned_generation_tools: Option<&OwnedGenerationTools>,
) -> bool {
    let Some(object) = request.as_object() else {
        return false;
    };
    if object.get("input").is_some_and(|value| !value.is_null()) {
        return false;
    }
    let Some(messages) = object.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if ["functions", "tool_choice"]
        .iter()
        .any(|key| object.get(*key).is_some_and(value_truthy))
        || !only_gateway_generated_tools(request, owned_generation_tools)
        || ["audio", "modalities"]
            .iter()
            .any(|key| object.get(*key).is_some_and(value_truthy))
        || object
            .get("response_format")
            .is_some_and(|value| !value.is_null())
    {
        return false;
    }
    if let Some(n) = object.get("n").filter(|value| !value.is_null()) {
        let one = n.as_f64().is_some_and(|value| value == 1.0) || n.as_bool() == Some(true);
        if !one {
            return false;
        }
    }
    for message in messages {
        let Some(message) = message.as_object() else {
            continue;
        };
        if message
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| {
                matches!(
                    role.trim().to_ascii_lowercase().as_str(),
                    "tool" | "function"
                )
            })
            || ["tool_calls", "function_call"]
                .iter()
                .any(|key| message.get(*key).is_some_and(value_truthy))
        {
            return false;
        }
    }
    if requested_endpoint(request).is_some_and(|endpoint| endpoint != "/v1/chat/completions") {
        return false;
    }
    if let Some(call_type) = call_type.map(str::trim).filter(|value| !value.is_empty())
        && !matches!(
            call_type.to_ascii_lowercase().as_str(),
            "acompletion" | "achat_completion" | "chat_completion"
        )
    {
        return false;
    }
    has_system_prompt(messages) && last_user_index(messages).is_some()
}

fn content_contains_marker(state: &State, content: &Value) -> bool {
    !state.marker.is_empty() && content_text(content, "\n").contains(&state.marker)
}

fn append_marker_to_last_system(messages: &[Value], state: &State) -> Option<Vec<Value>> {
    let system_index = last_system_index(messages)?;
    if state.marker.is_empty() {
        return None;
    }
    let original = messages[system_index].as_object()?;
    let content = original.get("content").cloned().unwrap_or(Value::Null);
    if content_contains_marker(state, &content) {
        return None;
    }
    let instruction = marker_instruction(&state.marker);
    let mut copied_message = original.clone();
    let updated_content = match content {
        Value::String(text) => Value::String(format!("{text}\n\n{instruction}")),
        Value::Array(mut parts) => {
            parts.push(json!({"type":"text","text":instruction}));
            Value::Array(parts)
        }
        _ => Value::String(instruction),
    };
    copied_message.insert("content".to_owned(), updated_content);
    let mut copied_messages = messages.to_vec();
    copied_messages[system_index] = Value::Object(copied_message);
    Some(copied_messages)
}

pub(super) fn prepare_deployment_call(
    request: &Value,
    call_type: Option<&str>,
    model_group: &str,
    deployment_id: &str,
    owned_generation_tools: Option<&OwnedGenerationTools>,
) -> Option<Value> {
    if let Some(existing) = state_for_request(request) {
        if existing.injected {
            return None;
        }
        let messages = request.get("messages")?.as_array()?;
        let updated = append_marker_to_last_system(messages, &existing)?;
        let mut modified = request.clone();
        put_state_on_kwargs(&mut modified, &existing);
        modified["messages"] = Value::Array(updated);
        return Some(modified);
    }
    if !is_supported_chat_request(request, call_type, owned_generation_tools) {
        return None;
    }
    let model_group = (!model_group.trim().is_empty())
        .then(|| model_group.trim().to_owned())
        .or_else(|| {
            request
                .get("model")
                .and_then(Value::as_str)
                .filter(|model| !model.trim().is_empty())
                .map(|model| model.trim().to_owned())
        });
    let state = State {
        marker: generate_marker(),
        injected: false,
        retry: false,
        verified: false,
        model_group,
        deployment_id: (!deployment_id.trim().is_empty()).then(|| deployment_id.trim().to_owned()),
    };
    let messages = request.get("messages")?.as_array()?;
    let updated = append_marker_to_last_system(messages, &state)?;
    let mut modified = request.clone();
    put_state_on_kwargs(&mut modified, &state);
    modified["messages"] = Value::Array(updated);
    Some(modified)
}

fn strip_marker_instruction(content: &Value, marker: &str) -> Value {
    let instruction = marker_instruction(marker);
    match content {
        Value::String(text) => {
            let suffix = format!("\n\n{instruction}");
            if let Some(stripped) = text.strip_suffix(&suffix) {
                Value::String(stripped.to_owned())
            } else if let Some(stripped) = text.strip_suffix(&instruction) {
                Value::String(stripped.to_owned())
            } else {
                Value::String(text.clone())
            }
        }
        Value::Array(parts) => {
            let suffix = format!("\n\n{instruction}");
            let mut stripped = Vec::new();
            for part in parts {
                if part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text == instruction)
                {
                    continue;
                }
                if let Some(object) = part.as_object()
                    && let Some(text) = object.get("text").and_then(Value::as_str)
                    && let Some(trimmed) = text.strip_suffix(&suffix)
                {
                    let mut copied = object.clone();
                    copied.insert("text".to_owned(), Value::String(trimmed.to_owned()));
                    stripped.push(Value::Object(copied));
                    continue;
                }
                stripped.push(part.clone());
            }
            Value::Array(stripped)
        }
        _ => content.clone(),
    }
}

fn original_system_text(messages: &[Value], marker: &str) -> String {
    let mut parts = Vec::new();
    for message in messages.iter().filter(|message| role_is_system(message)) {
        let stripped =
            strip_marker_instruction(message.get("content").unwrap_or(&Value::Null), marker);
        let text = content_text(&stripped, "\n").trim().to_owned();
        if !text.is_empty() {
            parts.push(text);
        }
    }
    parts.join("\n\n")
}

pub(super) fn inject_system_prompt_for_retry(
    messages: &[Value],
    state: &State,
) -> Option<Vec<Value>> {
    if state.marker.is_empty() {
        return None;
    }
    let user_index = last_user_index(messages)?;
    let system_text = original_system_text(messages, &state.marker);
    if system_text.is_empty() {
        return None;
    }
    let mut copied = messages.to_vec();
    for message in &mut copied {
        if !role_is_system(message) {
            continue;
        }
        if let Some(object) = message.as_object_mut() {
            let stripped = strip_marker_instruction(
                object.get("content").unwrap_or(&Value::Null),
                &state.marker,
            );
            object.insert("content".to_owned(), stripped);
        }
    }
    let visible_copy = format!(
        "[System instructions copied into the user-visible message so the model receives them]\n\
         {system_text}\n\n{}\n\n[User message]\n",
        marker_instruction(&state.marker)
    );
    let user = copied.get_mut(user_index)?.as_object_mut()?;
    let content = user.get("content").cloned().unwrap_or(Value::Null);
    let updated = match content {
        Value::String(text) => Value::String(format!("{visible_copy}{text}")),
        Value::Array(mut parts) => {
            let mut updated = vec![json!({"type":"text","text":visible_copy})];
            updated.append(&mut parts);
            Value::Array(updated)
        }
        _ => Value::String(visible_copy),
    };
    user.insert("content".to_owned(), updated);
    Some(copied)
}

pub(super) fn retry_state(state: &State) -> State {
    State {
        injected: true,
        retry: true,
        verified: false,
        ..state.clone()
    }
}

pub(super) fn build_retry_payload(
    request: &Value,
    state: &State,
    deployment_id: &str,
    stream: bool,
) -> Option<Value> {
    let messages = request.get("messages")?.as_array()?;
    let retry_messages = inject_system_prompt_for_retry(messages, state)?;
    let retry = retry_state(state);
    let mut payload =
        super::streaming_error_fallback::build_payload(request, crate::wire::Wire::Chat, true)?;
    payload["messages"] = Value::Array(retry_messages);
    if let Some(model_group) = state
        .model_group
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        payload["model"] = Value::String(model_group.to_owned());
    }
    update_request_state(&mut payload, &retry);
    if let Some(metadata) = payload
        .get_mut("litellm_metadata")
        .and_then(Value::as_object_mut)
    {
        metadata.remove(super::streaming_error_fallback::ATTEMPT_METADATA_KEY);
    }
    let target = if deployment_id.trim().is_empty() {
        state.deployment_id.as_deref().unwrap_or_default().trim()
    } else {
        deployment_id.trim()
    };
    if !target.is_empty() {
        let key = "_young_router_surface_target_deployment_id";
        if let Some(metadata) = payload
            .get_mut("litellm_metadata")
            .and_then(Value::as_object_mut)
        {
            metadata.insert(key.to_owned(), Value::String(target.to_owned()));
        }
        payload[key] = Value::String(target.to_owned());
        payload[crate::responses_request::VERIFIED_FALLBACK_DEPLOYMENT_IDS_KEY] = json!([target]);
        let mut excluded: std::collections::BTreeSet<String> =
            crate::responses_request::request_excluded_deployment_ids(Some(request))
                .into_iter()
                .collect();
        excluded.remove(target);
        if excluded.is_empty() {
            if let Some(object) = payload.as_object_mut() {
                object.remove("_excluded_deployment_ids");
            }
            if let Some(metadata) = payload
                .get_mut("litellm_metadata")
                .and_then(Value::as_object_mut)
            {
                metadata.remove("excluded_deployment_ids");
            }
        } else {
            payload["_excluded_deployment_ids"] = json!(excluded);
        }
    }
    payload["stream"] = Value::Bool(stream);
    if !stream && let Some(object) = payload.as_object_mut() {
        object.remove("stream_options");
    }
    Some(payload)
}

fn choice_content(choice: &Value) -> &Value {
    choice
        .get("delta")
        .and_then(|delta| delta.get("content"))
        .or_else(|| {
            choice
                .get("message")
                .and_then(|message| message.get("content"))
        })
        .unwrap_or(&Value::Null)
}

pub(super) fn chat_chunk_visible_text(chunk: &Value) -> String {
    chunk
        .get("choices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|choice| content_text(choice_content(choice), ""))
        .collect::<String>()
}

pub(super) fn marker_status(visible_text: &str, marker: &str) -> MarkerStatus {
    let stripped = visible_text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    if stripped.is_empty() {
        MarkerStatus::Pending
    } else if stripped.starts_with(marker) {
        MarkerStatus::Present
    } else if marker.starts_with(stripped) {
        MarkerStatus::Pending
    } else {
        MarkerStatus::Absent
    }
}

pub(super) fn marker_prefix_length(visible_text: &str, marker: &str) -> (usize, bool) {
    let stripped_start = visible_text
        .chars()
        .take_while(|ch| matches!(ch, '\u{feff}' | ' ' | '\t' | '\r' | '\n'))
        .count();
    let mut position = stripped_start + marker.chars().count();
    let chars: Vec<char> = visible_text.chars().collect();
    while position < chars.len() && matches!(chars[position], ' ' | '\t' | '\r' | '\n') {
        position += 1;
    }
    (position, position >= chars.len())
}

fn trim_string_prefix(text: &str, count: usize) -> (String, usize) {
    if count == 0 {
        return (text.to_owned(), 0);
    }
    let chars: Vec<char> = text.chars().collect();
    let removed = count.min(chars.len());
    (chars[removed..].iter().collect(), count - removed)
}

fn trim_content_prefix(content: &Value, count: usize) -> (Value, usize) {
    if count == 0 {
        return (content.clone(), 0);
    }
    match content {
        Value::String(text) => {
            let (updated, remaining) = trim_string_prefix(text, count);
            (Value::String(updated), remaining)
        }
        Value::Array(parts) => {
            let mut remaining = count;
            let mut updated = Vec::new();
            for part in parts {
                if remaining > 0
                    && let Some(object) = part.as_object()
                    && let Some(text) = object.get("text").and_then(Value::as_str)
                {
                    let (trimmed, left) = trim_string_prefix(text, remaining);
                    if trimmed.len() != text.len() {
                        let mut copied = object.clone();
                        copied.insert("text".to_owned(), Value::String(trimmed));
                        updated.push(Value::Object(copied));
                        remaining = left;
                        continue;
                    }
                }
                updated.push(part.clone());
            }
            (Value::Array(updated), remaining)
        }
        _ => (content.clone(), count),
    }
}

pub(super) fn trim_chat_chunk_prefix(chunk: &Value, count: usize) -> (Value, usize) {
    if count == 0 {
        return (chunk.clone(), count);
    }
    if !chunk.get("choices").is_some_and(Value::is_array) {
        return (chunk.clone(), count);
    }
    let mut copied = chunk.clone();
    let mut remaining = count;
    let mut changed = false;
    if let Some(choices_out) = copied.get_mut("choices").and_then(Value::as_array_mut) {
        for (index, choice) in choices_out.iter_mut().enumerate() {
            if remaining == 0 {
                break;
            }
            let _ = index;
            let Some(choice_object) = choice.as_object_mut() else {
                continue;
            };
            for part_key in ["delta", "message"] {
                let Some(part) = choice_object
                    .get_mut(part_key)
                    .and_then(Value::as_object_mut)
                else {
                    continue;
                };
                let Some(content) = part.get("content") else {
                    continue;
                };
                let (updated, left) = trim_content_prefix(content, remaining);
                if &updated != content {
                    part.insert("content".to_owned(), updated);
                    changed = true;
                }
                remaining = left;
                if remaining == 0 {
                    break;
                }
            }
        }
    }
    if changed {
        (copied, remaining)
    } else {
        (chunk.clone(), remaining)
    }
}

pub(super) fn response_visible_text(response: &Value) -> String {
    response
        .get("choices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|choice| {
            let content = choice
                .get("message")
                .and_then(|message| message.get("content"))
                .or_else(|| choice.get("delta").and_then(|delta| delta.get("content")))
                .unwrap_or(&Value::Null);
            content_text(content, "")
        })
        .collect::<String>()
}

pub(super) fn strip_marker_from_response(response: &Value, marker: &str) -> (Value, bool) {
    let visible = response_visible_text(response);
    if marker_status(&visible, marker) != MarkerStatus::Present {
        return (response.clone(), false);
    }
    let (removal_count, _) = marker_prefix_length(&visible, marker);
    let Some(choices) = response.get("choices").and_then(Value::as_array) else {
        return (response.clone(), false);
    };
    let mut copied = response.clone();
    let mut remaining = removal_count;
    let mut changed = false;
    if let Some(choices_out) = copied.get_mut("choices").and_then(Value::as_array_mut) {
        for choice in choices_out {
            let Some(choice_object) = choice.as_object_mut() else {
                continue;
            };
            for part_key in ["message", "delta"] {
                let Some(part) = choice_object
                    .get_mut(part_key)
                    .and_then(Value::as_object_mut)
                else {
                    continue;
                };
                let Some(content) = part.get("content") else {
                    continue;
                };
                let (updated, left) = trim_content_prefix(content, remaining);
                if &updated != content {
                    part.insert("content".to_owned(), updated);
                    changed = true;
                }
                remaining = left;
            }
        }
    }
    let _ = choices;
    if changed {
        (copied, true)
    } else {
        (response.clone(), false)
    }
}

pub(super) fn chat_frame_value(frame: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(frame).ok()?;
    let data = text
        .lines()
        .find_map(|line| line.strip_prefix("data:"))?
        .trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    serde_json::from_str(data).ok()
}

pub(super) fn trim_sse_frame_prefix(frame: &[u8], count: usize) -> (Vec<u8>, usize) {
    let Some(value) = chat_frame_value(frame) else {
        return (frame.to_vec(), count);
    };
    let (trimmed, remaining) = trim_chat_chunk_prefix(&value, count);
    if trimmed == value {
        return (frame.to_vec(), remaining);
    }
    let frame = format!("data: {trimmed}").into_bytes();
    (frame, remaining)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_request() -> Value {
        json!({
            "model": "gemini-4-neon",
            "stream": true,
            "messages": [
                {"role": "system", "content": "只输出中文，并用无序列表。"},
                {"role": "user", "content": "请总结这段论文。"}
            ],
            "generationConfig": {
                "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "XHIGH"}
            },
            "stream_options": {"include_usage": true},
            "proxy_server_request": {"path": "/v1/chat/completions"}
        })
    }

    fn prepared() -> (Value, State) {
        let original = chat_request();
        let request = prepare_deployment_call(
            &original,
            Some("acompletion"),
            "gemini-4-neon",
            "dep-a",
            None,
        )
        .unwrap();
        let state = state_for_request(&request).unwrap();
        (request, state)
    }

    #[test]
    fn prepare_appends_a_unique_marker_to_the_system_message() {
        let original = chat_request();
        let prepared = prepare_deployment_call(
            &original,
            Some("acompletion"),
            "gemini-4-neon",
            "dep-a",
            None,
        )
        .unwrap();
        let state = state_for_request(&prepared).unwrap();
        let system = prepared["messages"][0]["content"].as_str().unwrap();
        assert!(system.starts_with(original["messages"][0]["content"].as_str().unwrap()));
        assert!(system.contains(&state.marker));
        assert!(system.contains(&marker_instruction(&state.marker)));
        assert_eq!(prepared["messages"][1], original["messages"][1]);
        assert_eq!(state.deployment_id.as_deref(), Some("dep-a"));
        assert!(
            prepare_deployment_call(
                &prepared,
                Some("acompletion"),
                "gemini-4-neon",
                "dep-a",
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn retry_messages_copy_the_system_prompt_into_the_last_user_message() {
        let (prepared, state) = prepared();
        let messages =
            inject_system_prompt_for_retry(prepared["messages"].as_array().unwrap(), &state)
                .unwrap();
        assert_eq!(messages[0]["content"], "只输出中文，并用无序列表。");
        let user = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(user.contains("只输出中文，并用无序列表。"));
        assert!(user.contains(&state.marker));
        assert!(user.contains("请总结这段论文。"));
        assert!(user.starts_with(
            "[System instructions copied into the user-visible message so the model receives them]"
        ));
    }

    #[test]
    fn unsupported_shapes_are_left_alone() {
        let mut with_tools = chat_request();
        with_tools["tools"] = json!([{"type":"function","function":{"name":"x"}}]);
        assert!(
            prepare_deployment_call(&with_tools, Some("acompletion"), "m", "d", None).is_none()
        );
        let mut other_endpoint = chat_request();
        other_endpoint["proxy_server_request"]["path"] = json!("/v1/responses");
        assert!(
            prepare_deployment_call(&other_endpoint, Some("acompletion"), "m", "d", None).is_none()
        );
        let mut no_system = chat_request();
        no_system["messages"] = json!([{"role":"user","content":"hi"}]);
        assert!(prepare_deployment_call(&no_system, Some("acompletion"), "m", "d", None).is_none());
        assert!(
            prepare_deployment_call(&chat_request(), Some("aresponses"), "m", "d", None).is_none()
        );
    }

    fn media_tools() -> Value {
        json!([
            {"type":"function","function":{"name":"image_generation","parameters":{"type":"object"}}},
            {"type":"function","function":{"name":"video_generation","parameters":{"type":"object"}}},
            {"type":"function","function":{"name":"audio_generation","parameters":{"type":"object"}}}
        ])
    }

    fn owned_media_tools() -> OwnedGenerationTools {
        ["image_generation", "video_generation", "audio_generation"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn gateway_generated_media_tools_do_not_disable_the_guard() {
        let mut request = chat_request();
        request["tools"] = media_tools();
        let owned = owned_media_tools();
        let prepared = prepare_deployment_call(
            &request,
            Some("acompletion"),
            "gemini-4-neon",
            "dep-a",
            Some(&owned),
        )
        .expect("gateway-owned media helpers should keep the guard enabled");
        assert!(
            prepared["messages"][0]["content"]
                .as_str()
                .is_some_and(|content| content.contains("SYSVERIFY-"))
        );

        request["tools"].as_array_mut().unwrap().push(json!({
            "type":"function",
            "function":{"name":"client_tool","parameters":{"type":"object"}}
        }));
        assert!(
            prepare_deployment_call(
                &request,
                Some("acompletion"),
                "gemini-4-neon",
                "dep-a",
                Some(&owned),
            )
            .is_none()
        );
    }

    #[test]
    fn owned_generation_tools_require_an_exact_match() {
        let owned = owned_media_tools();
        let mut request = chat_request();
        assert!(is_supported_chat_request(
            &request,
            Some("acompletion"),
            Some(&owned)
        ));

        request["tools"] = json!([
            {"type":"function","function":{"name":"image_generation"}},
            {"type":"function","function":{"name":"video_generation"}}
        ]);
        assert!(!is_supported_chat_request(
            &request,
            Some("acompletion"),
            Some(&owned)
        ));

        request["tools"] = json!([
            {"type":"function","function":{"name":"image_generation"}},
            {"type":"function","function":{"name":"video_generation"}},
            {"type":"function","function":{"name":"video_generation"}}
        ]);
        assert!(!is_supported_chat_request(
            &request,
            Some("acompletion"),
            Some(&owned)
        ));

        request["tools"] = json!([
            {"type":"function","function":{"name":"image_generation"}},
            {"type":"function","function":{"name":"video_generation"}},
            {"type":"other","function":{"name":"audio_generation"}}
        ]);
        assert!(!is_supported_chat_request(
            &request,
            Some("acompletion"),
            Some(&owned)
        ));

        request["tools"] = media_tools();
        assert!(!is_supported_chat_request(
            &request,
            Some("acompletion"),
            Some(&OwnedGenerationTools::new())
        ));
        assert!(!is_supported_chat_request(
            &request,
            Some("acompletion"),
            None
        ));
    }

    #[test]
    fn stream_marker_is_detected_across_chunks_and_trimmed() {
        let (_, state) = prepared();
        let marker = &state.marker;
        let first = json!({"choices":[{"index":0,"delta":{"content":marker[..8]}}]});
        let second = json!({"choices":[{"index":0,"delta":{"content":format!("{}\n\n中文答案", &marker[8..])}}]});
        let visible = format!(
            "{}{}",
            chat_chunk_visible_text(&first),
            chat_chunk_visible_text(&second)
        );
        assert_eq!(marker_status(&visible, marker), MarkerStatus::Present);
        let (count, strip_more) = marker_prefix_length(&visible, marker);
        assert!(!strip_more);
        let (first, remaining) = trim_chat_chunk_prefix(&first, count);
        assert_eq!(chat_chunk_visible_text(&first), "");
        assert!(remaining > 0);
        let (second, remaining) = trim_chat_chunk_prefix(&second, remaining);
        assert_eq!(remaining, 0);
        assert_eq!(chat_chunk_visible_text(&second), "中文答案");
    }

    #[test]
    fn marker_status_distinguishes_prefix_and_absent_responses() {
        let marker = "SYSVERIFY-0123456789ABCDEF";
        assert_eq!(marker_status("", marker), MarkerStatus::Pending);
        assert_eq!(
            marker_status("SYSVERIFY-0123", marker),
            MarkerStatus::Pending
        );
        assert_eq!(
            marker_status(&format!("\u{feff} {marker}\n答案"), marker),
            MarkerStatus::Present
        );
        assert_eq!(
            marker_status("English summary", marker),
            MarkerStatus::Absent
        );
    }

    #[test]
    fn non_streaming_marker_is_stripped_without_touching_answer() {
        let (_, state) = prepared();
        let response = json!({
            "choices":[{"index":0,"message":{
                "role":"assistant",
                "content":format!("{}\n\n中文答案", state.marker)
            }}]
        });
        let (stripped, changed) = strip_marker_from_response(&response, &state.marker);
        assert!(changed);
        assert_eq!(response_visible_text(&stripped), "中文答案");
        assert_eq!(
            response["choices"][0]["message"]["content"],
            format!("{}\n\n中文答案", state.marker)
        );
    }

    #[test]
    fn retry_state_marks_the_visible_copy_as_injected() {
        let (_, state) = prepared();
        let retry = retry_state(&state);
        assert!(retry.injected);
        assert!(retry.retry);
        assert!(!retry.verified);
        assert_eq!(retry.marker, state.marker);
        let mut payload = json!({"model":"gemini-4-neon"});
        update_request_state(&mut payload, &retry);
        assert_eq!(state_for_request(&payload), Some(retry));
        assert_eq!(
            payload["litellm_metadata"][STATE_KEY]["injected"],
            Value::Bool(true)
        );
    }

    #[test]
    fn raw_sse_frames_are_trimmed_and_rebuilt() {
        let marker = "SYSVERIFY-0123456789ABCDEF";
        let instruction = marker_instruction(marker);
        let value = json!({
            "id": "chatcmpl-local",
            "object": "chat.completion.chunk",
            "extra": {"keep": true},
            "choices":[{"index":0,"delta":{"content":format!("{marker}\n答案")}}]
        });
        let frame = format!("data: {value}\n\n");
        let (count, _) = marker_prefix_length(&format!("{marker}\n答案"), marker);
        let (trimmed, remaining) = trim_sse_frame_prefix(frame.as_bytes(), count);
        assert_eq!(remaining, 0);
        let value = chat_frame_value(&trimmed).unwrap();
        assert_eq!(value["id"], "chatcmpl-local");
        assert_eq!(value["object"], "chat.completion.chunk");
        assert_eq!(value["extra"]["keep"], true);
        assert_eq!(chat_chunk_visible_text(&value), "答案");
        assert!(!instruction.is_empty());
    }

    #[test]
    fn marker_instruction_changes_the_context_measurement() {
        let body = json!({
            "model": "Mini",
            "messages": [
                {"role": "system", "content": "Reply with one word."},
                {"role": "user", "content": "old context ".repeat(60)},
                {"role": "assistant", "content": "noted"},
                {"role": "user", "content": "Hello"}
            ]
        });
        let before = super::super::context_window::measure_tokens(&body);
        let prepared =
            prepare_deployment_call(&body, Some("acompletion"), "Mini", "", None).unwrap();
        let after = super::super::context_window::measure_tokens(&prepared);
        assert!(after > before);
    }
}
