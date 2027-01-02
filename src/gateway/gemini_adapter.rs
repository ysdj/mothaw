//! Gemini `generateContent` client wire adaptation.
//!
//! LiteLLM serves the Google GenAI endpoints by adapting their JSON bodies to
//! Chat Completions for ordinary OpenAI/Anthropic-compatible deployments, then
//! translating the completion output back.  This module reproduces that wire
//! transformation without performing routing.  It covers:
//!
//! * public endpoint path parsing;
//! * Gemini request JSON to internal Chat request JSON;
//! * Chat completion JSON to Gemini response JSON; and
//! * Chat SSE to Gemini SSE, including usage/finish deferral and streaming tool
//!   argument accumulation.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use axum::body::{Body, Bytes};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GeminiAction {
    GenerateContent,
    StreamGenerateContent,
}

impl GeminiAction {
    pub(crate) fn is_streaming(self) -> bool {
        self == Self::StreamGenerateContent
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GeminiEndpoint {
    pub model: String,
    pub action: GeminiAction,
}

/// Parse both Google GenAI public aliases for a model action.  The model name
/// is captured greedily and may itself contain `/`.
///
/// Starlette matches the route against the percent-decoded path (`{model_name:path}`
/// captures decoded text, inclusive of an empty model), while a decoded newline
/// breaks the `...` regex DotAll match and falls through to the 404 route miss.
/// The caller resolves an empty model from `body.model` afterwards.
pub(crate) fn parse_path(path: &str) -> Option<GeminiEndpoint> {
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    let remainder = decoded
        .strip_prefix("/v1beta/models/")
        .or_else(|| decoded.strip_prefix("/models/"))?;
    let (model, action) = if let Some(model) = remainder.strip_suffix(":streamGenerateContent") {
        (model, GeminiAction::StreamGenerateContent)
    } else if let Some(model) = remainder.strip_suffix(":generateContent") {
        (model, GeminiAction::GenerateContent)
    } else {
        return None;
    };
    if model.contains(['\n', '\r']) {
        return None;
    }
    Some(GeminiEndpoint {
        model: model.to_owned(),
        action,
    })
}

/// Resolve the model the same way LiteLLM's endpoints do.  The endpoint passes
/// the captured path model as `resolve_inference_model(..., endpoint_model)`,
/// which takes precedence over any `model` key copied into the body.
pub(crate) fn model_for_request<'a>(_body: &'a Value, path_model: &'a str) -> Option<&'a str> {
    (!path_model.is_empty()).then_some(path_model)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ToChatOptions {
    pub streaming: bool,
    /// Whether the selected deployment accepts Chat `response_format`.
    /// LiteLLM probes provider capabilities per deployment; ordinary
    /// OpenAI-compatible deployments support it, which is the default here.
    pub response_format_supported: bool,
}

impl Default for ToChatOptions {
    fn default() -> Self {
        Self {
            streaming: false,
            response_format_supported: true,
        }
    }
}

/// Error shape that LiteLLM surfaces for malformed GenAI input or output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GeminiAdapterError {
    pub status_code: u16,
    pub message: String,
    pub error_type: &'static str,
    pub param: Option<&'static str>,
    pub code: &'static str,
}

impl GeminiAdapterError {
    fn missing_contents() -> Self {
        Self {
            status_code: 400,
            message: "agenerate_content: Missing required parameter: 'contents'.".into(),
            error_type: "invalid_request_error",
            param: Some("contents"),
            code: "400",
        }
    }

    fn invalid_contents() -> Self {
        Self {
            status_code: 400,
            message: "contents must be an object or an array".into(),
            error_type: "invalid_request_error",
            param: Some("contents"),
            code: "400",
        }
    }

    fn generation_config(message: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            message: message.into(),
            error_type: "invalid_request_error",
            param: Some("generationConfig"),
            code: "400",
        }
    }

    fn invalid_completion(message: impl Into<String>) -> Self {
        Self {
            status_code: 500,
            message: message.into(),
            error_type: "internal_server_error",
            param: None,
            code: "500",
        }
    }

    fn invalid_stream_chunk(message: impl Into<String>) -> Self {
        Self {
            status_code: 500,
            message: message.into(),
            error_type: "internal_server_error",
            param: None,
            code: "500",
        }
    }

    /// OpenAI/LiteLLM proxy error envelope used before a stream starts.
    pub(crate) fn error_body(&self) -> Value {
        let mut error = Map::new();
        error.insert("message".into(), self.message.clone().into());
        error.insert("type".into(), self.error_type.into());
        if let Some(param) = self.param {
            error.insert("param".into(), param.into());
        }
        error.insert("code".into(), self.code.into());
        json!({"error": Value::Object(error)})
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn first_truthy<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find(|value| python_truthy(value))
}

fn first_non_null<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find(|value| !value.is_null())
}

fn matching_config_field(object: &Map<String, Value>) -> Option<(&str, &Value)> {
    for key in ["config", "generationConfig", "generation_config"] {
        if let Some(value) = object.get(key).filter(|value| python_truthy(value)) {
            return Some((key, value));
        }
    }
    None
}

fn is_google_number_string(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    if bytes
        .get(index)
        .is_some_and(|byte| matches!(byte, b'+' | b'-'))
    {
        index += 1;
    }
    let integer_start = index;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
    }
    let integer_digits = index - integer_start;
    let mut fraction_digits = 0;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        fraction_digits = index - start;
    }
    if integer_digits == 0 && fraction_digits == 0 {
        return false;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if bytes
            .get(index)
            .is_some_and(|byte| matches!(byte, b'+' | b'-'))
        {
            index += 1;
        }
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return false;
        }
    }
    index == bytes.len()
}

fn google_float(value: &Value, param: &str) -> Result<f64, GeminiAdapterError> {
    let parsed = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) if is_google_number_string(text) => text.parse::<f64>().ok(),
        _ => None,
    };
    parsed.filter(|number| number.is_finite()).ok_or_else(|| {
        GeminiAdapterError::generation_config(format!(
            "generationConfig {param}: Input should be a valid number"
        ))
    })
}

fn google_integer(value: &Value, param: &str) -> Result<i64, GeminiAdapterError> {
    let parsed = match value {
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(value)
            } else if number
                .as_f64()
                .is_some_and(|value| value.is_finite() && value.fract() == 0.0)
            {
                number.as_f64().map(|value| value as i64)
            } else {
                None
            }
        }
        Value::String(text)
            if {
                let digits = text.strip_prefix(['+', '-']).unwrap_or(text.as_str());
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            } =>
        {
            text.parse::<i64>().ok()
        }
        _ => None,
    };
    parsed.ok_or_else(|| {
        GeminiAdapterError::generation_config(format!(
            "generationConfig {param}: Input should be a valid integer"
        ))
    })
}

fn stop_sequences(value: &Value) -> Result<Value, GeminiAdapterError> {
    match value {
        Value::String(_) => Ok(value.clone()),
        Value::Array(items) if items.iter().all(Value::is_string) => Ok(value.clone()),
        _ => Err(GeminiAdapterError::generation_config(
            "generationConfig stopSequences/stop_sequences: Input should be a valid string or list of strings",
        )),
    }
}

fn apply_completion_params(
    config: &Map<String, Value>,
    output: &mut Map<String, Value>,
) -> Result<(), GeminiAdapterError> {
    if let Some(value) = first_non_null(config, &["temperature"]) {
        output.insert(
            "temperature".into(),
            google_float(value, "temperature")?.into(),
        );
    }
    if let Some(value) = first_non_null(config, &["maxOutputTokens", "max_output_tokens"]) {
        output.insert(
            "max_tokens".into(),
            google_integer(value, "maxOutputTokens/max_output_tokens")?.into(),
        );
    }
    if let Some(value) = first_non_null(config, &["topP", "top_p"]) {
        output.insert("top_p".into(), google_float(value, "topP/top_p")?.into());
    }
    if let Some(value) = first_non_null(config, &["stopSequences", "stop_sequences"]) {
        output.insert("stop".into(), stop_sequences(value)?);
    }
    Ok(())
}

fn normalize_json_schema_types(value: &Value, depth: usize) -> Value {
    if depth >= 100 {
        return value.clone();
    }
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| normalize_json_schema_types(item, depth + 1))
                .collect(),
        ),
        Value::Object(object) => {
            let mut normalized = Map::new();
            for (key, value) in object {
                let value = if key == "type"
                    && let Some(kind) = value.as_str()
                    && matches!(
                        kind,
                        "BOOLEAN" | "STRING" | "ARRAY" | "OBJECT" | "NUMBER" | "INTEGER" | "NULL"
                    ) {
                    Value::String(kind.to_ascii_lowercase())
                } else if value.is_object() || value.is_array() {
                    normalize_json_schema_types(value, depth + 1)
                } else {
                    value.clone()
                };
                normalized.insert(key.clone(), value);
            }
            Value::Object(normalized)
        }
        _ => value.clone(),
    }
}

fn filter_value_from_dict(value: &mut Value, target: &str, depth: usize) {
    if depth > 100 {
        return;
    }
    match value {
        Value::Object(object) => {
            let keys = object.keys().cloned().collect::<Vec<_>>();
            for key in keys {
                if key == target {
                    object.remove(&key);
                } else if let Some(child) = object.get_mut(&key) {
                    match child {
                        Value::Object(_) => filter_value_from_dict(child, target, depth + 1),
                        Value::Array(items) => {
                            for item in items {
                                if item.is_object() {
                                    filter_value_from_dict(item, target, depth + 1);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if item.is_object() {
                    filter_value_from_dict(item, target, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn response_format(config: Option<&Map<String, Value>>) -> Option<Value> {
    let config = config?;
    if first_non_null(config, &["responseMimeType", "response_mime_type"])
        .is_some_and(|mime| mime.as_str() != Some("application/json"))
    {
        return None;
    }
    let raw_schema = first_non_null(
        config,
        &[
            "responseJsonSchema",
            "response_json_schema",
            "responseSchema",
            "response_schema",
        ],
    )?;
    let Some(mut schema) = raw_schema.as_object().cloned().map(Value::Object) else {
        return None;
    };
    schema = normalize_json_schema_types(&schema, 0);
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return None;
    }
    for key in ["propertyOrdering", "property_ordering"] {
        filter_value_from_dict(&mut schema, key, 0);
    }
    Some(json!({
        "type": "json_schema",
        "json_schema": {"name": "response", "schema": schema}
    }))
}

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

fn image_part(source: String, mime: String) -> Value {
    let mut image_url = Map::new();
    image_url.insert("url".into(), source.into());
    image_url.insert("format".into(), mime.into());
    let mut part = Map::new();
    part.insert("type".into(), "image_url".into());
    part.insert("image_url".into(), Value::Object(image_url));
    Value::Object(part)
}

fn file_part(source: String, inline: bool, mime: Option<String>) -> Value {
    let mut file = Map::new();
    if inline && let Some(mime) = mime.as_ref() {
        file.insert("file_data".into(), source.into());
        file.insert("format".into(), mime.clone().into());
    } else if let Some(mime) = mime.as_ref() {
        file.insert("file_id".into(), source.into());
        file.insert("format".into(), mime.clone().into());
    } else {
        file.insert("file_id".into(), source.into());
    }
    let mut part = Map::new();
    part.insert("type".into(), "file".into());
    part.insert("file".into(), Value::Object(file));
    Value::Object(part)
}

fn optional_string<'a>(object: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
    match object.get(key) {
        None => Some(None),
        Some(value) => value.as_str().map(Some),
    }
}

fn validated_inline_data(value: Option<&Value>) -> Option<(String, Option<String>)> {
    let object = value?.as_object()?;
    let data = object.get("data")?.as_str()?.to_owned();
    let mime_a = optional_string(object, "mime_type")?.filter(|mime| !mime.is_empty());
    let mime_b = optional_string(object, "mimeType")?.filter(|mime| !mime.is_empty());
    Some((data, mime_a.or(mime_b).map(str::to_owned)))
}

fn validated_file_data(value: Option<&Value>) -> Option<(String, Option<String>)> {
    let object = value?.as_object()?;
    let uri_a = optional_string(object, "file_uri")?;
    let uri_b = optional_string(object, "fileUri")?;
    let mime_a = optional_string(object, "mime_type")?;
    let mime_b = optional_string(object, "mimeType")?;
    let uri = uri_a
        .filter(|uri| !uri.is_empty())
        .or(uri_b)
        .unwrap_or_default()
        .to_owned();
    let mime = mime_a
        .filter(|mime| !mime.is_empty())
        .or(mime_b.filter(|mime| !mime.is_empty()))
        .map(str::to_owned);
    Some((uri, mime))
}

fn genai_media_part(part: &Map<String, Value>) -> Option<Value> {
    let inline = validated_inline_data(part.get("inline_data"))
        .or_else(|| validated_inline_data(part.get("inlineData")));
    let file = validated_file_data(part.get("file_data"))
        .or_else(|| validated_file_data(part.get("fileData")));
    let mime = match &inline {
        Some((_, mime)) => mime.clone().or_else(|| Some("image/jpeg".into())),
        None => file.as_ref().and_then(|(_, mime)| mime.clone()),
    };
    let source = match &inline {
        Some((data, _)) => format!(
            "data:{};base64,{data}",
            mime.as_deref().unwrap_or("image/jpeg")
        ),
        None => file
            .as_ref()
            .map(|(uri, _)| uri.clone())
            .unwrap_or_default(),
    };
    if source.is_empty() {
        return None;
    }
    if mime
        .as_deref()
        .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"))
    {
        return Some(image_part(
            source,
            mime.unwrap_or_else(|| "image/jpeg".into()),
        ));
    }
    Some(file_part(source, inline.is_some(), mime))
}

fn message_part(part: &Value) -> Option<Value> {
    if let Some(text) = part.as_str() {
        return Some(json!({"type":"text","text":text}));
    }
    let object = part.as_object()?;
    if let Some(text) = object.get("text").and_then(Value::as_str) {
        return Some(json!({"type":"text","text":text}));
    }
    genai_media_part(object)
}

fn content_parts(value: Option<&Value>) -> Vec<&Value> {
    match value {
        Some(Value::Object(_)) => value.into_iter().collect(),
        Some(Value::Array(items)) => items.iter().collect(),
        _ => Vec::new(),
    }
}

#[derive(Default)]
struct ToolCallIds {
    used: BTreeSet<String>,
    pending: HashMap<String, VecDeque<String>>,
}

impl ToolCallIds {
    fn fresh(&mut self, name: &str) -> String {
        let base = format!("call_{name}");
        if self.used.insert(base.clone()) {
            return base;
        }
        let mut suffix = 2;
        loop {
            let candidate = format!("{base}_{suffix}");
            if self.used.insert(candidate.clone()) {
                return candidate;
            }
            suffix += 1;
        }
    }

    fn call(&mut self, name: &str, explicit: Option<&str>) -> String {
        let id = match explicit {
            Some(id) => {
                self.used.insert(id.to_owned());
                id.to_owned()
            }
            None => self.fresh(name),
        };
        self.pending
            .entry(name.to_owned())
            .or_default()
            .push_back(id.clone());
        id
    }

    fn response(&mut self, name: &str, explicit: Option<&str>) -> String {
        if let Some(id) = explicit {
            if let Some(pending) = self.pending.get_mut(name)
                && let Some(position) = pending.iter().position(|candidate| candidate == id)
            {
                pending.remove(position);
            }
            return id.to_owned();
        }
        self.pending
            .get_mut(name)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| self.fresh(name))
    }
}

fn function_id(value: &Map<String, Value>) -> Option<&str> {
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn function_response(part: &Value, ids: &mut ToolCallIds) -> Option<Value> {
    let object = part.as_object()?;
    let response = ["functionResponse", "function_response"]
        .into_iter()
        .filter_map(|key| object.get(key).and_then(Value::as_object))
        .find(|response| response.get("name").is_none_or(Value::is_string))?;
    if let Some(name) = response.get("name") {
        name.as_str()?;
    }
    let name = response
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let call_id = ids.response(name, function_id(response));
    let result = python_json_dumps(response.get("response").unwrap_or(&json!({})));
    let mut media = Vec::new();
    if let Some(Value::Array(parts)) = response.get("parts") {
        for part in parts {
            if let Some(converted) = message_part(part) {
                media.push(converted);
            }
        }
    }
    let content = if media.is_empty() {
        Value::String(result)
    } else {
        let mut content = vec![json!({"type":"text","text":result})];
        content.extend(media);
        Value::Array(content)
    };
    Some(json!({
        "role": "tool",
        "tool_call_id": call_id,
        "content": content,
    }))
}

fn function_call(part: &Value, ids: &mut ToolCallIds) -> Option<Value> {
    let object = part.as_object()?;
    let call = ["functionCall", "function_call"]
        .into_iter()
        .filter_map(|key| object.get(key).and_then(Value::as_object))
        .find(|call| call.get("name").is_none_or(Value::is_string))?;
    if let Some(name) = call.get("name") {
        name.as_str()?;
    }
    let name = call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let function_name = call.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = python_json_dumps(call.get("args").unwrap_or(&json!({})));
    let call_id = ids.call(name, function_id(call));
    Some(json!({
        "id": call_id,
        "type": "function",
        "function": {"name": function_name, "arguments": arguments},
    }))
}

fn content_messages(content: &Value, ids: &mut ToolCallIds) -> Vec<Value> {
    let Some(object) = content.as_object() else {
        return Vec::new();
    };
    let parts = content_parts(object.get("parts"));
    let role = match object.get("role") {
        None => "user",
        Some(role) => match role.as_str() {
            Some(role) => role,
            None => return Vec::new(),
        },
    };
    match role {
        "user" => {
            let converted = parts
                .iter()
                .filter_map(|part| message_part(part))
                .collect::<Vec<_>>();
            let mut messages = Vec::new();
            if !converted.is_empty() {
                let content = if converted.len() == 1 && converted[0]["type"] == "text" {
                    converted[0]["text"].clone()
                } else {
                    Value::Array(converted)
                };
                messages.push(json!({"role":"user","content":content}));
            }
            for part in parts {
                if let Some(response) = function_response(part, ids) {
                    messages.push(response);
                }
            }
            messages
        }
        "model" => {
            let converted = parts
                .iter()
                .filter_map(|part| message_part(part))
                .collect::<Vec<_>>();
            let text = converted
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<String>();
            let calls = parts
                .iter()
                .filter_map(|part| function_call(part, ids))
                .collect::<Vec<_>>();
            let responses = parts
                .iter()
                .filter_map(|part| function_response(part, ids))
                .collect::<Vec<_>>();
            // Antigravity labels function results as `model` instead of
            // Gemini's usual `user`.  The parts determine what the content
            // is; a response-only block must not become an empty assistant
            // turn that hides every tool result from the upstream.
            if converted.is_empty() && calls.is_empty() {
                return responses;
            }
            let assistant_content = if converted.iter().any(|part| part["type"] != "text") {
                Value::Array(converted)
            } else if text.is_empty() {
                Value::Null
            } else {
                Value::String(text)
            };
            let mut message = Map::new();
            message.insert("role".into(), "assistant".into());
            message.insert("content".into(), assistant_content);
            if !calls.is_empty() {
                message.insert("tool_calls".into(), Value::Array(calls));
            }
            let mut messages = vec![Value::Object(message)];
            messages.extend(responses);
            messages
        }
        _ => Vec::new(),
    }
}

fn system_message(system_instruction: Option<&Value>) -> Option<Value> {
    let parts = system_instruction?.get("parts")?.as_array()?;
    let first = parts.first()?.as_object()?;
    let text = first.get("text")?;
    Some(json!({"role":"system","content":text}))
}

fn normalize_tool_schema(mut tool: Value) -> Value {
    if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut)
        && let Some(parameters) = function.get_mut("parameters")
    {
        *parameters = normalize_json_schema_types(parameters, 0);
    }
    tool
}

fn openai_tools(tools: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(tools)) = tools else {
        return Vec::new();
    };
    let mut output = Vec::new();
    for tool in tools {
        let Some(tool) = tool.as_object() else {
            continue;
        };
        let Some(Value::Array(declarations)) = tool.get("functionDeclarations") else {
            continue;
        };
        for declaration in declarations {
            let Some(declaration) = declaration.as_object() else {
                continue;
            };
            let mut function = Map::new();
            function.insert(
                "name".into(),
                declaration
                    .get("name")
                    .cloned()
                    .unwrap_or_else(|| "".into()),
            );
            if let Some(description) = declaration.get("description") {
                function.insert("description".into(), description.clone());
            }
            if let Some(parameters) =
                first_non_null(declaration, &["parametersJsonSchema", "parameters"])
                    .and_then(Value::as_object)
            {
                function.insert("parameters".into(), Value::Object(parameters.clone()));
            }
            output.push(normalize_tool_schema(json!({
                "type": "function",
                "function": Value::Object(function),
            })));
        }
    }
    output
}

fn openai_tool_choice(tool_config: Option<&Value>) -> Option<&'static str> {
    let config = tool_config?.as_object()?;
    let mode = config
        .get("functionCallingConfig")
        .and_then(Value::as_object)
        .and_then(|config| config.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("AUTO");
    Some(match mode {
        "ANY" => "required",
        "NONE" => "none",
        _ => "auto",
    })
}

fn translate_to_chat(
    body: &Value,
    model: &str,
    options: ToChatOptions,
    strict_config: bool,
) -> Result<Option<Value>, GeminiAdapterError> {
    let Some(body) = body.as_object() else {
        return Ok(None);
    };
    let Some(contents) = body.get("contents") else {
        return Ok(None);
    };
    if !contents.is_object() && !contents.is_array() {
        return Ok(None);
    }
    let selected_config = matching_config_field(body);
    let config = match selected_config {
        Some((_, Value::Object(config))) => Some(config),
        Some((field, value)) if strict_config && python_truthy(value) => {
            return Err(GeminiAdapterError::generation_config(format!(
                "{field} must be an object"
            )));
        }
        _ => None,
    };

    let system_instruction = first_truthy(body, &["systemInstruction", "system_instruction"]);
    let mut messages = Vec::new();
    if let Some(system) = system_message(system_instruction) {
        messages.push(system);
    }
    let contents = match contents {
        Value::Array(items) => items.as_slice(),
        value => std::slice::from_ref(value),
    };
    let mut tool_call_ids = ToolCallIds::default();
    for content in contents {
        messages.extend(content_messages(content, &mut tool_call_ids));
    }

    let mut request = Map::new();
    request.insert("model".into(), model.into());
    request.insert("messages".into(), Value::Array(messages));
    if let Some(config) = config {
        apply_completion_params(config, &mut request)?;
    }
    if options.response_format_supported
        && let Some(format) = response_format(config)
    {
        request.insert("response_format".into(), format);
    }
    let tools = openai_tools(body.get("tools"));
    if !tools.is_empty() {
        request.insert("tools".into(), Value::Array(tools));
    }
    let tool_config = first_truthy(body, &["toolConfig", "tool_config"]);
    if let Some(choice) = openai_tool_choice(tool_config) {
        request.insert("tool_choice".into(), choice.into());
    }
    if options.streaming {
        request.insert("stream".into(), true.into());
        let stream_options = body
            .get("stream_options")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"include_usage":true}));
        request.insert("stream_options".into(), stream_options);
    }
    Ok(Some(Value::Object(request)))
}

/// Low-level counterpart of LiteLLM's
/// `generate_content_body_to_completion`: invalid `contents` returns `None`.
#[cfg(test)]
pub(crate) fn generate_content_body_to_completion(
    body: &Value,
    model: &str,
) -> Result<Option<Value>, GeminiAdapterError> {
    translate_to_chat(body, model, ToChatOptions::default(), false)
}

/// Convert a public Gemini request body into the synthetic Chat request used
/// through the gateway.  Missing or non-container `contents` is rejected.
pub(crate) fn to_chat_request(
    body: &Value,
    model: &str,
    options: ToChatOptions,
) -> Result<Value, GeminiAdapterError> {
    let Some(object) = body.as_object() else {
        return Err(GeminiAdapterError::invalid_contents());
    };
    if !object.contains_key("contents") {
        return Err(GeminiAdapterError::missing_contents());
    }
    translate_to_chat(body, model, options, true)?.ok_or_else(GeminiAdapterError::invalid_contents)
}

fn map_finish_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("length") => "MAX_TOKENS",
        Some("content_filter") => "SAFETY",
        _ => "STOP",
    }
}

fn usage_counts(usage: Option<&Value>) -> Map<String, Value> {
    let object = usage.and_then(Value::as_object);
    let count = |key: &str| -> Value {
        object
            .and_then(|object| object.get(key))
            .and_then(Value::as_i64)
            .or_else(|| {
                object
                    .and_then(|object| object.get(key))
                    .and_then(Value::as_u64)
                    .and_then(|value| i64::try_from(value).ok())
            })
            .unwrap_or(0)
            .into()
    };
    let mut mapped = Map::new();
    mapped.insert("promptTokenCount".into(), count("prompt_tokens"));
    mapped.insert("candidatesTokenCount".into(), count("completion_tokens"));
    mapped.insert("totalTokenCount".into(), count("total_tokens"));
    mapped
}

fn response_usage(response: &Value) -> Option<Value> {
    response
        .get("usage")
        .filter(|usage| !usage.is_null())
        .map(|usage| Value::Object(usage_counts(Some(usage))))
}

fn zero_usage() -> Value {
    Value::Object(usage_counts(None))
}

fn response_tool_parts(message: &Map<String, Value>) -> Vec<Value> {
    let mut parts = Vec::new();
    let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return parts;
    };
    for tool_call in tool_calls {
        let Some(tool_call) = tool_call.as_object() else {
            continue;
        };
        if tool_call.get("type").and_then(Value::as_str) == Some("custom") {
            continue;
        }
        let Some(function) = tool_call.get("function").and_then(Value::as_object) else {
            continue;
        };
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or("undefined_tool_name");
        let arguments = function
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("");
        let args = if arguments.is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}))
        };
        parts.push(json!({"functionCall":{"name":name,"args":args}}));
    }
    parts
}

/// Convert a non-streaming Chat completion JSON object to Gemini response
/// JSON.  A Chat response without choices is rejected just as LiteLLM does.
pub(crate) fn completion_to_generate_content(
    response: &Value,
) -> Result<Value, GeminiAdapterError> {
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(Value::as_object)
        .ok_or_else(|| {
            GeminiAdapterError::invalid_completion("Invalid completion response: no choices found")
        })?;
    let message = choice
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            GeminiAdapterError::invalid_completion(
                "Invalid completion response: no message found in choice",
            )
        })?;

    let mut parts = Vec::new();
    if let Some(content) = message.get("content").filter(|value| python_truthy(value)) {
        parts.push(json!({"text": content}));
    }
    parts.extend(response_tool_parts(message));
    if parts.is_empty() {
        parts.push(json!({"text":""}));
    }

    let mut content = Map::new();
    content.insert("parts".into(), Value::Array(parts));
    content.insert("role".into(), "model".into());
    let mut candidate = Map::new();
    candidate.insert("content".into(), Value::Object(content));
    candidate.insert(
        "finishReason".into(),
        map_finish_reason(choice.get("finish_reason").and_then(Value::as_str)).into(),
    );
    candidate.insert("index".into(), 0.into());
    candidate.insert("safetyRatings".into(), Value::Array(Vec::new()));

    let mut output = Map::new();
    output.insert(
        "candidates".into(),
        Value::Array(vec![Value::Object(candidate)]),
    );
    output.insert(
        "usageMetadata".into(),
        response_usage(response).unwrap_or_else(zero_usage),
    );
    Ok(Value::Object(output))
}

#[derive(Clone, Debug, Default)]
struct ToolAccumulator {
    name: String,
    arguments: String,
}

/// Stateful translation of parsed Chat streaming chunks to Gemini events.
#[derive(Debug, Default)]
pub(crate) struct GeminiStreamTranslator {
    accumulated_tool_calls: BTreeMap<i64, ToolAccumulator>,
    finish_chunk_awaiting_usage: Option<Value>,
}

impl GeminiStreamTranslator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn chunk_usage(chunk: &Value) -> Option<Value> {
        chunk
            .get("usage")
            .filter(|usage| usage.is_object())
            .map(|usage| Value::Object(usage_counts(Some(usage))))
    }

    fn usage_only_chunk(&mut self, chunk: &Value) -> Option<Value> {
        let usage = Self::chunk_usage(chunk)?;
        if let Some(mut finish) = self.finish_chunk_awaiting_usage.take() {
            finish["usageMetadata"] = usage;
            return Some(finish);
        }
        Some(json!({
            "candidates": [{
                "content": {"parts": [{"text":""}], "role": "model"},
                "index": 0,
            }],
            "usageMetadata": usage,
        }))
    }

    fn delta_parts(&mut self, delta: Option<&Map<String, Value>>) -> Vec<Value> {
        let mut parts = Vec::new();
        if let Some(content) = delta
            .and_then(|delta| delta.get("content"))
            .and_then(Value::as_str)
            .filter(|content| !content.is_empty())
        {
            parts.push(json!({"text":content}));
        }
        let Some(tool_calls) = delta
            .and_then(|delta| delta.get("tool_calls"))
            .and_then(Value::as_array)
        else {
            return parts;
        };
        for tool_call in tool_calls {
            let Some(tool_call) = tool_call.as_object() else {
                continue;
            };
            if tool_call.get("type").and_then(Value::as_str) == Some("custom") {
                continue;
            }
            let Some(index) = tool_call.get("index").and_then(Value::as_i64) else {
                continue;
            };
            let Some(function) = tool_call.get("function").and_then(Value::as_object) else {
                continue;
            };
            let function_name = function
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty());
            let args_chunk = function
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            if function_name.is_none() && args_chunk.is_empty() {
                continue;
            }
            let accumulator = self.accumulated_tool_calls.entry(index).or_default();
            if let Some(name) = function_name {
                accumulator.name = name.to_owned();
            }
            accumulator.arguments.push_str(args_chunk);
            let accumulated = accumulator.clone();
            if !accumulated.name.is_empty()
                && let Ok(args) = serde_json::from_str::<Value>(&accumulated.arguments)
            {
                parts.push(json!({
                    "functionCall": {"name": accumulated.name, "args": args}
                }));
                self.accumulated_tool_calls.remove(&index);
            }
        }
        parts
    }

    /// Translate one parsed Chat streaming JSON event.  Most calls yield zero
    /// or one Gemini event; finish-without-usage yields zero and is held until
    /// a usage-only chunk arrives or [`take_finish`](Self::take_finish) is
    /// called at EOF.
    pub(crate) fn translate(&mut self, chunk: &Value) -> Option<Value> {
        let has_choices = chunk
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| !choices.is_empty());
        if !has_choices && chunk.get("error").is_some_and(python_truthy) {
            return Some(chunk.clone());
        }
        let choice = has_choices
            .then(|| chunk.get("choices")?.as_array()?.first())
            .flatten()
            .and_then(Value::as_object);
        let Some(choice) = choice else {
            return self.usage_only_chunk(chunk);
        };
        let delta = choice.get("delta").and_then(Value::as_object);
        let parts = self.delta_parts(delta);
        let finish_reason = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty());
        if parts.is_empty() && finish_reason.is_none() {
            return self.usage_only_chunk(chunk);
        }

        let mut content = Map::new();
        content.insert("parts".into(), Value::Array(parts));
        content.insert("role".into(), "model".into());
        let mut candidate = Map::new();
        candidate.insert("content".into(), Value::Object(content));
        candidate.insert(
            "finishReason".into(),
            finish_reason
                .map(|reason| Value::String(map_finish_reason(Some(reason)).into()))
                .unwrap_or(Value::Null),
        );
        candidate.insert("index".into(), 0.into());
        candidate.insert("safetyRatings".into(), Value::Array(Vec::new()));
        let mut event = Map::new();
        event.insert(
            "candidates".into(),
            Value::Array(vec![Value::Object(candidate)]),
        );
        if finish_reason.is_none() {
            return Some(Value::Object(event));
        }
        if let Some(usage) = Self::chunk_usage(chunk) {
            event.insert("usageMetadata".into(), usage);
            return Some(Value::Object(event));
        }
        event.insert("usageMetadata".into(), zero_usage());
        self.finish_chunk_awaiting_usage = Some(Value::Object(event));
        None
    }

    /// Return the held finish event at EOF, with its zero usage metadata.
    pub(crate) fn take_finish(&mut self) -> Option<Value> {
        self.finish_chunk_awaiting_usage.take()
    }
}

fn encode_gemini_sse(event: &Value) -> Vec<u8> {
    format!("data: {}\n\n", python_json_dumps(event)).into_bytes()
}

/// Incrementally parses Chat SSE bytes and emits Gemini SSE bytes.
#[derive(Debug, Default)]
pub(crate) struct ChatToGeminiSse {
    translator: GeminiStreamTranslator,
    line: Vec<u8>,
    data_lines: Vec<String>,
    done: bool,
}

impl ChatToGeminiSse {
    pub(crate) fn new() -> Self {
        Self {
            translator: GeminiStreamTranslator::new(),
            ..Self::default()
        }
    }

    fn dispatch(&mut self, output: &mut Vec<u8>) -> Result<(), GeminiAdapterError> {
        let data_lines = std::mem::take(&mut self.data_lines);
        if data_lines.is_empty() {
            return Ok(());
        }
        let data = data_lines.join("\n");
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let event = serde_json::from_str::<Value>(&data).map_err(|error| {
            GeminiAdapterError::invalid_stream_chunk(format!("invalid Chat stream JSON: {error}"))
        })?;
        if let Some(translated) = self.translator.translate(&event) {
            output.extend_from_slice(&encode_gemini_sse(&translated));
        }
        Ok(())
    }

    /// Consume arbitrary byte chunks.  Complete SSE lines/events are emitted;
    /// partial lines stay buffered until the next chunk.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, GeminiAdapterError> {
        let mut output = Vec::new();
        if self.done {
            return Ok(output);
        }
        for &byte in chunk {
            if byte != b'\n' {
                self.line.push(byte);
                continue;
            }
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            let line = std::mem::take(&mut self.line);
            if line.is_empty() {
                self.dispatch(&mut output)?;
                if self.done {
                    break;
                }
                continue;
            }
            if line.starts_with(b"data:") {
                let value = &line[5..];
                let value = value.strip_prefix(b" ").unwrap_or(value);
                let text = std::str::from_utf8(value).map_err(|error| {
                    GeminiAdapterError::invalid_stream_chunk(format!(
                        "invalid UTF-8 in Chat stream: {error}"
                    ))
                })?;
                self.data_lines.push(text.to_owned());
            }
        }
        Ok(output)
    }

    /// Flush a deferred finish event.  This mirrors LiteLLM's
    /// `async_google_genai_sse_wrapper`: the held finish frame is emitted with
    /// zero usage at EOF, while unparseable accumulated tool arguments are not
    /// turned into an extra frame.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        self.translator
            .take_finish()
            .map(|event| encode_gemini_sse(&event))
            .unwrap_or_default()
    }
}

/// Recovery examines one event at a time. Native Gemini and the Chat adapter
/// both deliver arbitrary chunks, including several events in the same chunk.
pub(super) fn recovery_frames(body: Body) -> Body {
    let mut input = body.into_data_stream();
    Body::from_stream(async_stream::stream! {
        let mut pending = Vec::new();
        while let Some(chunk) = input.next().await {
            match chunk {
                Ok(bytes) => pending.extend_from_slice(&bytes),
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
            let mut offset = 0;
            while let Some((pos, size)) = super::sse_separator(&pending[offset..]) {
                let end = offset + pos + size;
                yield Ok(Bytes::copy_from_slice(&pending[offset..end]));
                offset = end;
            }
            pending.drain(..offset);
        }
        if !pending.is_empty() {
            yield Ok(Bytes::from(pending));
        }
    })
}

/// Wrap a Chat SSE body in a Gemini SSE body.  The wire error is emitted as a
/// Gemini data frame without an OpenAI `[DONE]` terminator.
pub(crate) fn wrap_chat_sse_body(body: Body) -> Body {
    let mut input = body.into_data_stream();
    let output = async_stream::stream! {
        let mut adapter = ChatToGeminiSse::new();
        while let Some(chunk) = input.next().await {
            let bytes = match chunk {
                Ok(bytes) => bytes,
                Err(_) => {
                    yield Ok::<Bytes, axum::Error>(Bytes::from(encode_gemini_sse(
                        &json!({"error":{
                            "message":"upstream stream failed",
                            "type":"internal_server_error",
                            "code":"500",
                        }}),
                    )));
                    return;
                }
            };
            match adapter.push(&bytes) {
                Ok(output) if !output.is_empty() => yield Ok::<Bytes, axum::Error>(Bytes::from(output)),
                Ok(_) => {}
                Err(error) => {
                    let _ = error;
                    yield Ok::<Bytes, axum::Error>(Bytes::from(
                        encode_gemini_sse(&json!({"error":{
                            "message":"upstream stream conversion failed",
                            "type":"internal_server_error",
                            "code":"500",
                        }})),
                    ));
                    return;
                }
            }
        }
        let trailing = adapter.finish();
        if !trailing.is_empty() {
            yield Ok(Bytes::from(trailing));
        }
    };
    Body::from_stream(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recovery_reads_coalesced_and_split_gemini_events_without_changing_bytes() {
        let chunks = [
            "data: {}\n\ndata: {\"candidates\":[{\"finishRea",
            "son\":\"STOP\"}]}\r\n\r",
            "\n",
        ];
        let body = Body::from_stream(futures_util::stream::iter(chunks.map(Ok::<_, axum::Error>)));
        let mut frames = recovery_frames(body).into_data_stream();
        assert_eq!(frames.next().await.unwrap().unwrap(), "data: {}\n\n");
        assert_eq!(
            frames.next().await.unwrap().unwrap(),
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\r\n\r\n"
        );
        assert!(frames.next().await.is_none());
    }

    fn sample_contents() -> Value {
        json!([{"role":"user","parts":[{"text":"hello"}]}])
    }

    #[test]
    fn parses_both_public_prefixes_and_actions() {
        assert_eq!(
            parse_path("/v1beta/models/gemini-2.5-flash:generateContent"),
            Some(GeminiEndpoint {
                model: "gemini-2.5-flash".into(),
                action: GeminiAction::GenerateContent,
            })
        );
        assert_eq!(
            parse_path("/models/vendor/model:streamGenerateContent"),
            Some(GeminiEndpoint {
                model: "vendor/model".into(),
                action: GeminiAction::StreamGenerateContent,
            })
        );
        assert_eq!(
            parse_path("/v1beta/models/:generateContent"),
            Some(GeminiEndpoint {
                model: "".into(),
                action: GeminiAction::GenerateContent,
            })
        );
        assert!(parse_path("/v1beta/models/gemini:countTokens").is_none());
    }

    #[test]
    fn request_model_uses_the_endpoint_path() {
        assert_eq!(
            model_for_request(&json!({}), "path-model"),
            Some("path-model")
        );
        assert_eq!(
            model_for_request(&json!({"model":"body-model"}), "path-model"),
            Some("path-model")
        );
        assert_eq!(
            model_for_request(&json!({"model":null}), "path-model"),
            Some("path-model")
        );
        assert_eq!(model_for_request(&json!({"model":"body-model"}), ""), None);
    }

    #[test]
    fn gemini_replay_tool_preserves_attachment_placeholder() {
        let response =
            json!({"functionResponse":{"name":"fetch","response":{},"parts":[{"text":"VID-001"}]}});
        assert_eq!(
            function_response(&response, &mut ToolCallIds::default()).unwrap()["content"][1]["text"],
            "VID-001"
        );
    }

    #[test]
    fn rich_request_mapping_matches_litellm_golden() {
        let body = json!({
            "contents": [
                {"role":"user","parts":[{"text":"a"},{"inlineData":{"mimeType":"image/png","data":"AA=="}}]},
                {"role":"model","parts":[{"text":"x"},{"functionCall":{"name":"lookup","args":{"q":1}}}]},
                {"role":"user","parts":[{"functionResponse":{"name":"lookup","response":{"ok":true},"parts":[{"inlineData":{"data":"BB==","mimeType":"image/jpeg"}}]}}]}
            ],
            "tools": [{"functionDeclarations":[{"name":"lookup","description":"d","parameters":{"type":"object","properties":{"q":{"type":"string"}}}}]}],
            "toolConfig": {"functionCallingConfig":{"mode":"ANY"}}
        });
        let actual = to_chat_request(&body, "M", ToChatOptions::default()).unwrap();
        let expected = json!({
            "model": "M",
            "messages": [
                {"role":"user","content":[{"type":"text","text":"a"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA==","format":"image/png"}}]},
                {"role":"assistant","content":"x","tool_calls":[{"id":"call_lookup","type":"function","function":{"name":"lookup","arguments":"{\"q\": 1}"}}]},
                {"role":"tool","tool_call_id":"call_lookup","content":[{"type":"text","text":"{\"ok\": true}"},{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,BB==","format":"image/jpeg"}}]}
            ],
            "tools": [{"type":"function","function":{"name":"lookup","description":"d","parameters":{"type":"object","properties":{"q":{"type":"string"}}}}}],
            "tool_choice": "required"
        });
        assert_eq!(actual, expected);
    }

    #[test]
    fn antigravity_model_role_tool_results_keep_their_call_ids_and_order() {
        let body = json!({
            "contents": [
                {"role":"user","parts":[{"text":"inspect the workspace"}]},
                {"role":"model","parts":[
                    {"functionCall":{"id":"c4ca20a0-4f68-4a0a-8541-d6a2e633e63a","name":"run_command","args":{"CommandLine":"ls -la"}},"thoughtSignature":"opaque"},
                    {"functionCall":{"id":"0e5b04e1-0ba9-4db5-96c3-b2bbfe25c372","name":"run_command","args":{"CommandLine":"date"}}}
                ]},
                {"role":"model","parts":[
                    {"functionResponse":{"id":"c4ca20a0-4f68-4a0a-8541-d6a2e633e63a","name":"run_command","response":{"output":"Cargo.toml\nREADME.md"}}},
                    {"functionResponse":{"id":"0e5b04e1-0ba9-4db5-96c3-b2bbfe25c372","name":"run_command","response":{"output":"Sat Jan  2 19:48:37 CST 2027"}}}
                ]}
            ]
        });
        let actual = to_chat_request(&body, "M", ToChatOptions::default()).unwrap();
        assert_eq!(
            actual["messages"],
            json!([
                {"role":"user","content":"inspect the workspace"},
                {"role":"assistant","content":null,"tool_calls":[
                    {"id":"c4ca20a0-4f68-4a0a-8541-d6a2e633e63a","type":"function","function":{"name":"run_command","arguments":"{\"CommandLine\": \"ls -la\"}"}},
                    {"id":"0e5b04e1-0ba9-4db5-96c3-b2bbfe25c372","type":"function","function":{"name":"run_command","arguments":"{\"CommandLine\": \"date\"}"}}
                ]},
                {"role":"tool","tool_call_id":"c4ca20a0-4f68-4a0a-8541-d6a2e633e63a","content":"{\"output\": \"Cargo.toml\\nREADME.md\"}"},
                {"role":"tool","tool_call_id":"0e5b04e1-0ba9-4db5-96c3-b2bbfe25c372","content":"{\"output\": \"Sat Jan  2 19:48:37 CST 2027\"}"}
            ])
        );
    }

    #[test]
    fn config_system_media_and_schema_rules_match_litellm() {
        let body = json!({
            "systemInstruction": {"parts":[{"text":"sys"},{"text":"ignored"}]},
            "contents": {"role":"user","parts":[
                {"fileData":{"fileUri":"gs://b/x","mimeType":"video/mp4"}},
                {"fileData":{"fileUri":"gs://b/y"}},
                {"inlineData":{"data":"QUJD","mimeType":"application/pdf"}},
                {"inlineData":{"data":"REVG"}}
            ]},
            "generationConfig": {
                "temperature":"0.7","maxOutputTokens":"12","topP":0.9,"stopSequences":["END"],
                "responseMimeType":"application/json",
                "responseSchema":{"type":"OBJECT","properties":{"a":{"type":"STRING"}},"propertyOrdering":["a"]}
            }
        });
        let actual = to_chat_request(&body, "M", ToChatOptions::default()).unwrap();
        assert_eq!(
            actual["messages"],
            json!([
                {"role":"system","content":"sys"},
                {"role":"user","content":[
                    {"type":"file","file":{"file_id":"gs://b/x","format":"video/mp4"}},
                    {"type":"file","file":{"file_id":"gs://b/y"}},
                    {"type":"file","file":{"file_data":"data:application/pdf;base64,QUJD","format":"application/pdf"}},
                    {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,REVG","format":"image/jpeg"}}
                ]}
            ])
        );
        assert_eq!(actual["temperature"], 0.7);
        assert_eq!(actual["max_tokens"], 12);
        assert_eq!(actual["top_p"], 0.9);
        assert_eq!(actual["stop"], json!(["END"]));
        assert_eq!(
            actual["response_format"],
            json!({
                "type":"json_schema",
                "json_schema":{"name":"response","schema":{"type":"object","properties":{"a":{"type":"string"}}}}
            })
        );
    }

    #[test]
    fn only_camel_function_declarations_are_forwarded_and_schemas_normalize() {
        let body = json!({
            "contents":sample_contents(),
            "tools":[
                {"function_declarations":[{"name":"snake"}]},
                {"functionDeclarations":[
                    {"name":"f","parametersJsonSchema":{"type":"OBJECT","properties":{"x":{"type":"STRING"}}},"parameters":{"type":"string"}},
                    {"name":"g","parameters":{"type":"OBJECT","properties":{"arr":{"type":"ARRAY","items":{"type":"INTEGER"}}}}},
                    {"name":"none"}
                ]},
                {"google_search":{}}
            ]
        });
        let actual = to_chat_request(&body, "M", ToChatOptions::default()).unwrap();
        assert_eq!(
            actual["tools"],
            json!([
                {"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"x":{"type":"string"}}}}},
                {"type":"function","function":{"name":"g","parameters":{"type":"object","properties":{"arr":{"type":"array","items":{"type":"integer"}}}}}},
                {"type":"function","function":{"name":"none"}}
            ])
        );
    }

    #[test]
    fn tool_choice_and_streaming_options_follow_litellm() {
        for (config, expected) in [
            (json!({"functionCallingConfig":{"mode":"AUTO"}}), "auto"),
            (json!({"functionCallingConfig":{"mode":"ANY"}}), "required"),
            (json!({"functionCallingConfig":{"mode":"NONE"}}), "none"),
            (json!({"function_calling_config":{"mode":"ANY"}}), "auto"),
        ] {
            let body = json!({"contents":sample_contents(),"toolConfig":config});
            let actual = to_chat_request(&body, "M", ToChatOptions::default()).unwrap();
            assert_eq!(actual["tool_choice"], expected);
        }
        let body = json!({"contents":sample_contents()});
        let actual = to_chat_request(
            &body,
            "M",
            ToChatOptions {
                streaming: true,
                response_format_supported: true,
            },
        )
        .unwrap();
        assert_eq!(actual["stream"], true);
        assert_eq!(actual["stream_options"], json!({"include_usage":true}));
    }

    #[test]
    fn config_validation_and_missing_contents_match_proxy_errors() {
        let missing = to_chat_request(&json!({}), "M", ToChatOptions::default()).unwrap_err();
        assert_eq!(
            missing.error_body(),
            json!({"error":{
                "message":"agenerate_content: Missing required parameter: 'contents'.",
                "type":"invalid_request_error","param":"contents","code":"400"
            }})
        );
        let invalid = to_chat_request(
            &json!({"contents":sample_contents(),"generationConfig":["bad"]}),
            "M",
            ToChatOptions::default(),
        )
        .unwrap_err();
        assert_eq!(invalid.status_code, 400);
        assert!(invalid.message.contains("must be an object"));
        for (config, needle) in [
            (json!({"temperature":"nope"}), "valid number"),
            (json!({"maxOutputTokens":"1.0"}), "valid integer"),
            (json!({"stopSequences":["ok",1]}), "valid string"),
        ] {
            let error = to_chat_request(
                &json!({"contents":sample_contents(),"generationConfig":config}),
                "M",
                ToChatOptions::default(),
            )
            .unwrap_err();
            assert!(error.message.contains(needle), "{}", error.message);
        }
        assert_eq!(
            generate_content_body_to_completion(&json!({"contents":null}), "M").unwrap(),
            None
        );
    }

    #[test]
    fn response_format_only_accepts_litellm_json_object_shapes() {
        let schema = json!({
            "type":"OBJECT",
            "properties":{"b":{"type":"NUMBER"},"a":{"type":"ARRAY","items":{"type":"BOOLEAN"}}},
            "propertyOrdering":["b","a"]
        });
        let request = |config: Value| {
            to_chat_request(
                &json!({"contents":sample_contents(),"generationConfig":config}),
                "M",
                ToChatOptions::default(),
            )
            .unwrap()
        };
        assert!(
            request(json!({"responseMimeType":"text/plain","responseSchema":schema}))
                .get("response_format")
                .is_none()
        );
        assert!(
            request(
                json!({"responseMimeType":"application/json","responseSchema":{"type":"string"}})
            )
            .get("response_format")
            .is_none()
        );
        let converted = request(json!({
            "responseMimeType":"application/json","responseJsonSchema":schema,
            "responseSchema":{"type":"object","properties":{"ignored":{"type":"string"}}}
        }));
        assert_eq!(
            converted["response_format"]["json_schema"]["schema"],
            json!({
                "type":"object",
                "properties":{"b":{"type":"number"},"a":{"type":"array","items":{"type":"boolean"}}}
            })
        );
        let body = json!({
            "contents":sample_contents(),
            "generationConfig":{"responseMimeType":"application/json","responseSchema":{"type":"object","properties":{}}}
        });
        let disabled = to_chat_request(
            &body,
            "M",
            ToChatOptions {
                streaming: false,
                response_format_supported: false,
            },
        )
        .unwrap();
        assert!(disabled.get("response_format").is_none());
    }

    #[test]
    fn snake_case_config_aliases_and_field_precedence_match_litellm() {
        let body = json!({
            "contents": sample_contents(),
            "config": {
                "temperature":"1",
                "max_output_tokens":3.0,
                "top_p":"0.5",
                "stop_sequences":"END",
                "response_mime_type":"application/json",
                "response_json_schema":{"type":"OBJECT","properties":{"x":{"type":"STRING"}}}
            },
            "generationConfig": {"temperature":999}
        });
        let converted = to_chat_request(&body, "M", ToChatOptions::default()).unwrap();
        assert_eq!(converted["temperature"], 1.0);
        assert_eq!(converted["max_tokens"], 3);
        assert_eq!(converted["top_p"], 0.5);
        assert_eq!(converted["stop"], "END");
        assert_eq!(
            converted["response_format"]["json_schema"]["schema"],
            json!({"type":"object","properties":{"x":{"type":"string"}}})
        );
    }

    #[test]
    fn function_response_media_and_snake_case_aliases_match_litellm() {
        let body = json!({
            "contents": [
                {"role":null,"parts":[{"text":"dropped"}]},
                {"role":"user","parts":[{"function_response":{
                    "response":{"中文":1},
                    "parts":[{"inline_data":{"mime_type":"image/png","data":"QQ=="}}]
                }}]}
            ]
        });
        let converted = to_chat_request(&body, "M", ToChatOptions::default()).unwrap();
        assert_eq!(
            converted["messages"],
            json!([{
                "role":"tool",
                "tool_call_id":"call_unknown",
                "content":[
                    {"type":"text","text":"{\"\\u4e2d\\u6587\": 1}"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,QQ==","format":"image/png"}}
                ]
            }])
        );
    }

    #[test]
    fn non_stream_completion_matches_litellm_golden() {
        let response = json!({
            "choices":[{"message":{"role":"assistant","content":"hello","tool_calls":[
                {"id":"x","type":"function","function":{"name":"lookup","arguments":"{\"q\":\"中\"}"}},
                {"id":"y","type":"function","function":{"name":"","arguments":"not json"}}
            ]},"finish_reason":"length"}],
            "usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14}
        });
        let actual = completion_to_generate_content(&response).unwrap();
        assert_eq!(
            actual,
            json!({
                "candidates":[{
                    "content":{"parts":[
                        {"text":"hello"},
                        {"functionCall":{"name":"lookup","args":{"q":"中"}}},
                        {"functionCall":{"name":"undefined_tool_name","args":{}}}
                    ],"role":"model"},
                    "finishReason":"MAX_TOKENS","index":0,"safetyRatings":[]
                }],
                "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"totalTokenCount":14}
            })
        );

        let empty = completion_to_generate_content(&json!({
            "choices":[{"message":{"role":"assistant","content":""},"finish_reason":"content_filter"}]
        }))
        .unwrap();
        assert_eq!(
            empty["candidates"][0]["content"]["parts"],
            json!([{"text":""}])
        );
        assert_eq!(empty["candidates"][0]["finishReason"], "SAFETY");
        assert_eq!(empty["usageMetadata"]["totalTokenCount"], 0);
    }

    fn event(frame: &str) -> Vec<u8> {
        format!("data: {frame}\n\n").into_bytes()
    }

    #[test]
    fn streaming_text_tool_usage_and_finish_match_litellm_golden() {
        let mut sse = ChatToGeminiSse::new();
        let chunks = [
            event(
                r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"hel"},"finish_reason":null}]}"#,
            ),
            event(r#"{"choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":"stop"}]}"#),
            event(
                r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14}}"#,
            ),
            event("[DONE]"),
        ];
        let mut output = Vec::new();
        for chunk in chunks {
            for part in chunk.chunks(7) {
                output.extend(sse.push(part).unwrap());
            }
        }
        output.extend(sse.finish());
        let text = String::from_utf8(output).unwrap();
        assert_eq!(
            text,
            concat!(
                "data: {\"candidates\": [{\"content\": {\"parts\": [{\"text\": \"hel\"}], \"role\": \"model\"}, \"finishReason\": null, \"index\": 0, \"safetyRatings\": []}]}\n\n",
                "data: {\"candidates\": [{\"content\": {\"parts\": [{\"text\": \"lo\"}], \"role\": \"model\"}, \"finishReason\": \"STOP\", \"index\": 0, \"safetyRatings\": []}], \"usageMetadata\": {\"promptTokenCount\": 10, \"candidatesTokenCount\": 4, \"totalTokenCount\": 14}}\n\n"
            )
        );
        assert!(!text.contains("[DONE]"));
        assert!(!text.contains("event:"));
    }

    #[test]
    fn streaming_accumulates_tool_arguments_and_defers_finish() {
        let mut translator = GeminiStreamTranslator::new();
        let first = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"lookup","arguments":"{\"q\":"}}]},"finish_reason":null}]});
        assert_eq!(translator.translate(&first), None);
        let second = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"tool_calls"}]});
        assert_eq!(translator.translate(&second), None);
        assert_eq!(
            translator.take_finish(),
            Some(json!({
                "candidates":[{
                    "content":{"parts":[{"functionCall":{"name":"lookup","args":{"q":1}}}],"role":"model"},
                    "finishReason":"STOP","index":0,"safetyRatings":[]
                }],
                "usageMetadata":{"promptTokenCount":0,"candidatesTokenCount":0,"totalTokenCount":0}
            }))
        );

        let mut empty = GeminiStreamTranslator::new();
        let finish =
            json!({"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":"stop"}]});
        assert_eq!(empty.translate(&finish), None);
        assert_eq!(
            empty.take_finish(),
            Some(json!({
                "candidates":[{"content":{"parts":[{"text":"x"}],"role":"model"},"finishReason":"STOP","index":0,"safetyRatings":[]}],
                "usageMetadata":{"promptTokenCount":0,"candidatesTokenCount":0,"totalTokenCount":0}
            }))
        );

        let mut usage_only = GeminiStreamTranslator::new();
        assert_eq!(
            usage_only.translate(&json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14}})),
            Some(json!({
                "candidates":[{"content":{"parts":[{"text":""}],"role":"model"},"index":0}],
                "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"totalTokenCount":14}
            }))
        );
    }

    #[test]
    fn streaming_retains_parts_when_finish_waits_for_usage_and_ignores_empty_delta() {
        let mut translator = GeminiStreamTranslator::new();
        assert_eq!(
            translator.translate(&json!({"choices":[{"index":0,"delta":{},"finish_reason":null}]})),
            None
        );
        let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]});
        assert_eq!(translator.translate(&finish), None);
        assert_eq!(
            translator.translate(&json!({"choices":[{"index":0,"delta":{},"finish_reason":null}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}})),
            Some(json!({
                "candidates":[{"content":{"parts":[],"role":"model"},"finishReason":"MAX_TOKENS","index":0,"safetyRatings":[]}],
                "usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":2,"totalTokenCount":3}
            }))
        );
    }

    #[test]
    fn streaming_present_usage_emits_immediately_and_name_can_follow_args() {
        let mut immediate = GeminiStreamTranslator::new();
        assert_eq!(
            immediate.translate(&json!({
                "choices":[{"index":0,"delta":{"content":"x"},"finish_reason":"stop"}],
                "usage":{}
            })),
            Some(json!({
                "candidates":[{"content":{"parts":[{"text":"x"}],"role":"model"},"finishReason":"STOP","index":0,"safetyRatings":[]}],
                "usageMetadata":{"promptTokenCount":0,"candidatesTokenCount":0,"totalTokenCount":0}
            }))
        );
        assert_eq!(immediate.take_finish(), None);

        let mut delayed_name = GeminiStreamTranslator::new();
        assert_eq!(
            delayed_name.translate(&json!({
                "choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"function":{"arguments":"{}"}}]},"finish_reason":null}]
            })),
            None
        );
        assert_eq!(
            delayed_name.translate(&json!({
                "choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"function":{"name":"lookup"}}]},"finish_reason":null}]
            })),
            Some(json!({
                "candidates":[{"content":{"parts":[{"functionCall":{"name":"lookup","args":{}}}],"role":"model"},"finishReason":null,"index":0,"safetyRatings":[]}]
            }))
        );
    }

    #[test]
    fn sse_error_events_pass_through_without_openai_envelope() {
        let mut adapter = ChatToGeminiSse::new();
        let mut output = Vec::new();
        for chunk in b"data: {\"error\":{\"message\":\"bad\"}}\r\n\r\n".chunks(3) {
            output.extend(adapter.push(chunk).unwrap());
        }
        output.extend(adapter.finish());
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "data: {\"error\": {\"message\": \"bad\"}}\n\n"
        );
    }

    #[test]
    fn python_json_format_matches_stream_wire_golden() {
        assert_eq!(
            python_json_dumps(&json!({"a":[1,true,null],"b":"中"})),
            "{\"a\": [1, true, null], \"b\": \"\\u4e2d\"}"
        );
    }

    #[tokio::test]
    async fn body_wrapper_handles_arbitrary_chunks_without_done() {
        use futures_util::stream;
        let raw = concat!(
            ": keepalive\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let bytes = raw.as_bytes().to_vec();
        let chunks = bytes
            .chunks(5)
            .map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk.to_vec())))
            .collect::<Vec<_>>();
        let output = axum::body::to_bytes(
            wrap_chat_sse_body(Body::from_stream(stream::iter(chunks))),
            1024 * 1024,
        )
        .await
        .unwrap();
        let output = String::from_utf8(output.to_vec()).unwrap();
        assert!(output.contains("\"text\": \"hi\""));
        assert!(output.contains("\"promptTokenCount\": 0"));
        assert!(!output.contains("[DONE]"));
    }
}
