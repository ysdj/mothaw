//! Restore Responses tool shapes for both ordinary and media follow-up requests.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

const TOOL_SEARCH_BRIDGE_FUNCTION_NAME: &str = "tool_search";
const RESPONSES_BRIDGE_NAMESPACE_KEY: &str = "x-young-router-responses-namespace";
const RESPONSES_BRIDGE_CUSTOM_TOOL_KEY: &str = "x-young-router-responses-custom-tool";

#[derive(Clone, Debug, Default)]
pub(crate) struct Restoration {
    namespace_by_name: HashMap<String, String>,
    custom_tool_names: HashSet<String>,
}

impl Restoration {
    pub(crate) fn from_request(request: &Value) -> Self {
        Self::from_parts(request.get("tools"), request.get("input"))
    }

    pub(crate) fn from_parts(request_tools: Option<&Value>, request_input: Option<&Value>) -> Self {
        let tool_search_tools = input_tool_search_output_tools(request_input);
        let additional_tools = input_additional_tools(request_input);

        let mut namespace_by_name = namespace_tool_map_from_tools(request_tools);
        namespace_by_name.extend(namespace_tool_map_from_tools(Some(&Value::Array(
            tool_search_tools.clone(),
        ))));
        namespace_by_name.extend(namespace_tool_map_from_tools(Some(&Value::Array(
            additional_tools.clone(),
        ))));

        let mut custom_tool_names = custom_tool_names_from_tools(request_tools);
        custom_tool_names.extend(custom_tool_names_from_tools(Some(&Value::Array(
            tool_search_tools,
        ))));
        custom_tool_names.extend(custom_tool_names_from_tools(Some(&Value::Array(
            additional_tools,
        ))));

        Self {
            namespace_by_name,
            custom_tool_names,
        }
    }

    pub(crate) fn restore_response(&self, response: &mut Value) {
        self.restore_response_with_normalization(response, true);
    }

    fn restore_response_with_normalization(
        &self,
        response: &mut Value,
        normalize_exec_input: bool,
    ) {
        let Some(output) = response
            .as_object_mut()
            .and_then(|object| object.get_mut("output"))
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        for item in output {
            let original = std::mem::take(item);
            *item = self.restore_item(original, normalize_exec_input);
        }
    }

    pub(crate) fn restore_item(&self, item: Value, normalize_exec_input: bool) -> Value {
        let converted = tool_search_call_from_function_call(item);
        let converted =
            restore_custom_tool_call(converted, &self.custom_tool_names, normalize_exec_input);
        restore_function_call_namespace(converted, &self.namespace_by_name)
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn first_truthy<'a>(values: impl IntoIterator<Item = Option<&'a Value>>) -> Option<&'a Value> {
    values
        .into_iter()
        .flatten()
        .find(|value| python_truthy(value))
}

fn python_string(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => value.to_string(),
    }
}

fn python_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => {
            serde_json::to_string(text).expect("serializing a JSON string cannot fail")
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(python_json_dumps)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(object) => format!(
            "{{{}}}",
            object
                .iter()
                .map(|(key, value)| {
                    format!("{}: {}", python_json_string(key), python_json_dumps(value))
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn python_json_string(text: &str) -> String {
    serde_json::to_string(text).expect("serializing a JSON string cannot fail")
}

fn parse_tool_search_arguments(arguments: &Value) -> Value {
    if arguments.is_null() {
        return Value::Object(Map::new());
    }
    let Some(text) = arguments.as_str() else {
        return arguments.clone();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Value::Object(Map::new());
    }
    serde_json::from_str::<Value>(trimmed).unwrap_or_else(|_| arguments.clone())
}

fn tool_search_call_from_function_call(item: Value) -> Value {
    let Some(object) = item.as_object() else {
        return item;
    };
    if object.get("type").and_then(Value::as_str) != Some("function_call")
        || object.get("name").and_then(Value::as_str) != Some(TOOL_SEARCH_BRIDGE_FUNCTION_NAME)
    {
        return item;
    }

    let empty = Value::String(String::new());
    let call_id = first_truthy([object.get("call_id"), object.get("id")])
        .cloned()
        .unwrap_or_else(|| empty.clone());
    let item_id = first_truthy([object.get("id"), Some(&call_id)])
        .cloned()
        .unwrap_or_else(|| empty.clone());
    let status = first_truthy([object.get("status")])
        .and_then(Value::as_str)
        .filter(|status| matches!(*status, "in_progress" | "completed" | "incomplete"))
        .unwrap_or("completed");
    let arguments = parse_tool_search_arguments(object.get("arguments").unwrap_or(&Value::Null));

    let mut payload = Map::new();
    payload.insert("id".into(), Value::String(python_string(&item_id)));
    payload.insert("type".into(), Value::String("tool_search_call".into()));
    payload.insert("call_id".into(), Value::String(python_string(&call_id)));
    payload.insert("arguments".into(), arguments);
    payload.insert("execution".into(), Value::String("client".into()));
    payload.insert("status".into(), Value::String(status.into()));
    if let Some(created_by) = object.get("created_by").filter(|value| !value.is_null()) {
        payload.insert("created_by".into(), created_by.clone());
    }
    Value::Object(payload)
}

fn custom_tool_item_id(value: &Value) -> Value {
    let Some(text) = value.as_str().filter(|text| !text.is_empty()) else {
        return value.clone();
    };
    if text.starts_with("ctc_") {
        return value.clone();
    }
    let suffix = text.strip_prefix("fc_").unwrap_or(text);
    Value::String(format!("ctc_{suffix}"))
}

fn custom_tool_input_from_chat_arguments(arguments: &Value) -> String {
    if arguments.is_null() {
        return String::new();
    }
    if let Some(text) = arguments.as_str() {
        let Ok(parsed) = serde_json::from_str::<Value>(text) else {
            return text.to_owned();
        };
        if let Some(input) = parsed
            .as_object()
            .and_then(|object| object.get("input"))
            .and_then(Value::as_str)
        {
            return input.to_owned();
        }
        return text.to_owned();
    }
    if let Some(input) = arguments
        .as_object()
        .and_then(|object| object.get("input"))
        .and_then(Value::as_str)
    {
        return input.to_owned();
    }
    python_json_dumps(arguments)
}

fn normalize_exec_custom_tool_input(value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };
    let patch = text.trim();
    if !(patch.starts_with("*** Begin Patch") && patch.ends_with("*** End Patch")) {
        return value.clone();
    }
    let quoted = python_json_string(patch);
    Value::String(format!("text(await tools.apply_patch({quoted}));"))
}

fn restore_custom_tool_call(
    item: Value,
    custom_tool_names: &HashSet<String>,
    normalize_exec_input: bool,
) -> Value {
    let Some(object) = item.as_object() else {
        return item;
    };
    if object.get("type").and_then(Value::as_str) != Some("function_call") {
        return item;
    }
    let Some(name) = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| custom_tool_names.contains(*name))
        .map(str::to_owned)
    else {
        return item;
    };

    let mut converted = object.clone();
    converted.insert("type".into(), Value::String("custom_tool_call".into()));
    if let Some(id) = converted.get("id").cloned() {
        converted.insert("id".into(), custom_tool_item_id(&id));
    }
    let arguments = converted.remove("arguments").unwrap_or(Value::Null);
    if !converted.contains_key("input") {
        converted.insert(
            "input".into(),
            Value::String(custom_tool_input_from_chat_arguments(&arguments)),
        );
    }
    if normalize_exec_input && name == "exec" {
        if let Some(input) = converted.get("input").cloned() {
            converted.insert("input".into(), normalize_exec_custom_tool_input(&input));
        }
    }
    if converted.get("status").is_none_or(Value::is_null) {
        converted.insert("status".into(), Value::String("completed".into()));
    }
    Value::Object(converted)
}

fn restore_function_call_namespace(
    item: Value,
    namespace_by_name: &HashMap<String, String>,
) -> Value {
    if namespace_by_name.is_empty() {
        return item;
    }
    let Some(object) = item.as_object() else {
        return item;
    };
    if !matches!(
        object.get("type").and_then(Value::as_str),
        Some("function_call" | "custom_tool_call")
    ) || object
        .get("namespace")
        .is_some_and(|namespace| !namespace.is_null())
    {
        return item;
    }
    let Some(namespace) = object
        .get("name")
        .and_then(Value::as_str)
        .and_then(|name| namespace_by_name.get(name))
    else {
        return item;
    };
    let mut converted = object.clone();
    converted.insert("namespace".into(), Value::String(namespace.clone()));
    Value::Object(converted)
}

fn valid_chat_tool_name(value: &Value) -> Option<String> {
    let name = value.as_str()?.trim();
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    Some(name.to_owned())
}

fn namespace_tool_map_from_tools(value: Option<&Value>) -> HashMap<String, String> {
    fn add(map: &mut HashMap<String, String>, name: Option<&str>, namespace: Option<&str>) {
        let (Some(name), Some(namespace)) = (name, namespace) else {
            return;
        };
        let (name, namespace) = (name.trim(), namespace.trim());
        if name.is_empty() || namespace.is_empty() {
            return;
        }
        map.entry(name.to_owned())
            .or_insert_with(|| namespace.to_owned());
    }

    fn visit(tool: &Value, inherited_namespace: Option<&str>, map: &mut HashMap<String, String>) {
        let Some(object) = tool.as_object() else {
            return;
        };
        let explicit = object
            .get(RESPONSES_BRIDGE_NAMESPACE_KEY)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty());
        let mut namespace = explicit.or(inherited_namespace);
        let tool_type = object.get("type").and_then(Value::as_str);
        if tool_type == Some("namespace") {
            if let Some(raw_namespace) = object.get("name").and_then(Value::as_str) {
                namespace = Some(raw_namespace.trim());
            }
            if let Some(children) = object.get("tools").and_then(Value::as_array) {
                for child in children {
                    visit(child, namespace, map);
                }
            }
            return;
        }
        if tool_type == Some("function") {
            let function_name = object
                .get("function")
                .and_then(Value::as_object)
                .and_then(|function| function.get("name").filter(|name| python_truthy(name)))
                .or_else(|| object.get("name").filter(|name| python_truthy(name)));
            add(map, function_name.and_then(Value::as_str), namespace);
            return;
        }
        if tool_type == Some("custom") {
            add(map, object.get("name").and_then(Value::as_str), namespace);
        }
    }

    let mut map = HashMap::new();
    if let Some(tools) = value.and_then(Value::as_array) {
        for tool in tools {
            visit(tool, None, &mut map);
        }
    }
    map
}

fn custom_tool_names_from_tools(value: Option<&Value>) -> HashSet<String> {
    fn visit(tool: &Value, names: &mut HashSet<String>) {
        let Some(object) = tool.as_object() else {
            return;
        };
        if object.get(RESPONSES_BRIDGE_CUSTOM_TOOL_KEY) == Some(&Value::Bool(true)) {
            if let Some(name) = object.get("name").and_then(valid_chat_tool_name) {
                names.insert(name);
            }
        }
        let tool_type = object.get("type").and_then(Value::as_str);
        if tool_type == Some("custom") {
            if let Some(name) = object.get("name").and_then(valid_chat_tool_name) {
                names.insert(name);
            }
            return;
        }
        if tool_type == Some("namespace") {
            if let Some(children) = object.get("tools").and_then(Value::as_array) {
                for child in children {
                    visit(child, names);
                }
            }
        }
    }

    let mut names = HashSet::new();
    if let Some(tools) = value.and_then(Value::as_array) {
        for tool in tools {
            visit(tool, &mut names);
        }
    }
    names
}

fn input_tool_search_output_tools(input: Option<&Value>) -> Vec<Value> {
    fn visit(value: &Value, tools: &mut Vec<Value>, depth: usize) {
        if depth > 8 || tools.len() >= 80 {
            return;
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    visit(item, tools, depth + 1);
                }
            }
            Value::Object(object) => {
                if object.get("type").and_then(Value::as_str) == Some("tool_search_output") {
                    if let Some(output) = object.get("tools").and_then(Value::as_array) {
                        for tool in output {
                            if tool.is_object() && tools.len() < 80 {
                                tools.push(tool.clone());
                            }
                        }
                    }
                    return;
                }
                for nested in object.values() {
                    if nested.is_object() || nested.is_array() {
                        visit(nested, tools, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }

    let mut tools = Vec::new();
    if let Some(input) = input {
        visit(input, &mut tools, 0);
    }
    tools
}

fn input_additional_tools(input: Option<&Value>) -> Vec<Value> {
    let Some(items) = input.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut tools = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("additional_tools") {
            continue;
        }
        if let Some(item_tools) = item.get("tools").and_then(Value::as_array) {
            tools.extend(item_tools.iter().filter(|tool| tool.is_object()).cloned());
        }
    }
    tools
}

fn json_string_token(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                let end = index + 1;
                let key = serde_json::from_str::<String>(&text[start..end]).ok()?;
                return Some((key, end - start));
            }
            b'\\' => {
                index += 1;
                let escape = *bytes.get(index)?;
                match escape {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => index += 1,
                    b'u' => {
                        let digits = text.get(index + 1..index + 5)?;
                        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                            return None;
                        }
                        index += 5;
                    }
                    _ => return None,
                }
            }
            0..=0x1f => return None,
            _ => index += 1,
        }
    }
    None
}

fn json_string_property_value_start(text: &str, property_name: &str) -> Option<usize> {
    let mut index = 0usize;
    loop {
        let key_start = text.get(index..)?.find('"')? + index;
        let (key, consumed) = json_string_token(text, key_start)?;
        if key == property_name {
            let colon = text.get(key_start + consumed..)?.find(':')? + key_start + consumed;
            let mut value_start = colon + 1;
            while let Some(character) = text.get(value_start..)?.chars().next() {
                if !character.is_whitespace() {
                    break;
                }
                value_start += character.len_utf8();
            }
            return (text.as_bytes().get(value_start) == Some(&b'"')).then_some(value_start);
        }
        index = key_start + consumed.max(1);
    }
}

fn json_string_prefix(text: &str) -> String {
    if !text.starts_with('"') {
        return String::new();
    }
    let mut output = String::new();
    let mut index = 1usize;
    while index < text.len() {
        let Some(character) = text.get(index..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        if character == '"' {
            break;
        }
        if character != '\\' {
            output.push(character);
            index += character.len_utf8();
            continue;
        }
        let escape_start = index + 1;
        let Some(escape) = text
            .get(escape_start..)
            .and_then(|rest| rest.chars().next())
        else {
            break;
        };
        if matches!(escape, '"' | '\\' | '/') {
            output.push(escape);
            index = escape_start + escape.len_utf8();
            continue;
        }
        let mapped = match escape {
            'b' => Some('\u{0008}'),
            'f' => Some('\u{000c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            _ => None,
        };
        if let Some(mapped) = mapped {
            output.push(mapped);
            index = escape_start + escape.len_utf8();
            continue;
        }
        if escape == 'u' {
            let digits_start = escape_start + 1;
            let Some(digits) = text.get(digits_start..digits_start + 4) else {
                break;
            };
            if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                break;
            }
            if let Ok(code) = u32::from_str_radix(digits, 16)
                && let Some(character) = char::from_u32(code)
            {
                output.push(character);
            } else {
                break;
            }
            index = digits_start + 4;
            continue;
        }
        break;
    }
    output
}

fn custom_tool_input_prefix_from_chat_arguments(arguments: &str) -> String {
    let parsed_input = custom_tool_input_from_chat_arguments(&Value::String(arguments.to_owned()));
    if parsed_input != arguments {
        return parsed_input;
    }
    let Some(input_start) = json_string_property_value_start(arguments, "input") else {
        return String::new();
    };
    json_string_prefix(&arguments[input_start..])
}

#[derive(Clone, Debug, Default)]
struct CustomToolInputDeltaTracker {
    arguments_by_item_id: HashMap<String, String>,
    input_by_item_id: HashMap<String, String>,
}

impl CustomToolInputDeltaTracker {
    fn append_arguments_delta(&mut self, item_id: &str, delta: &str) -> String {
        let arguments = self
            .arguments_by_item_id
            .entry(item_id.to_owned())
            .or_default();
        arguments.push_str(delta);
        let arguments = arguments.clone();
        self.new_input_delta(item_id, &arguments)
    }

    fn complete_arguments(&mut self, item_id: &str, arguments: &str) -> String {
        self.arguments_by_item_id
            .insert(item_id.to_owned(), arguments.to_owned());
        self.new_input_delta(item_id, arguments)
    }

    fn new_input_delta(&mut self, item_id: &str, arguments: &str) -> String {
        let input_text = custom_tool_input_prefix_from_chat_arguments(arguments);
        let mut previous = self
            .input_by_item_id
            .get(item_id)
            .cloned()
            .unwrap_or_default();
        if !input_text.starts_with(&previous) {
            previous.clear();
        }
        let delta = input_text[previous.len()..].to_owned();
        self.input_by_item_id.insert(item_id.to_owned(), input_text);
        delta
    }
}

fn stream_function_arguments_event_item_id(event: &Value) -> Option<String> {
    for key in ["item_id", "call_id", "id"] {
        let Some(value) = event
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        return Some(value.to_owned());
    }
    None
}

fn stream_output_item_key(item: &Value) -> Option<String> {
    if let Some(id) = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    item.get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn normalize_custom_tool_input_event(
    event: &mut Value,
    custom_tool_item_ids: &HashSet<String>,
    input_delta_tracker: &mut CustomToolInputDeltaTracker,
) -> bool {
    let Some(event_type) = event.get("type").and_then(Value::as_str).map(str::to_owned) else {
        return true;
    };
    if !matches!(
        event_type.as_str(),
        "response.function_call_arguments.delta" | "response.function_call_arguments.done"
    ) {
        return true;
    }
    let Some(raw_item_id) = stream_function_arguments_event_item_id(event) else {
        return true;
    };
    let item_id = custom_tool_item_id(&Value::String(raw_item_id.clone()));
    let Some(item_id) = item_id
        .as_str()
        .filter(|item_id| custom_tool_item_ids.contains(*item_id))
    else {
        return true;
    };
    let item_id = item_id.to_owned();

    if raw_item_id != item_id {
        let Some(object) = event.as_object_mut() else {
            return true;
        };
        for key in ["item_id", "id"] {
            if object.get(key).and_then(Value::as_str) == Some(raw_item_id.as_str()) {
                object.insert(key.into(), Value::String(item_id.clone()));
            }
        }
    }

    if event_type.ends_with(".delta") {
        let Some(delta) = event.get("delta").and_then(Value::as_str) else {
            return false;
        };
        let input_delta = input_delta_tracker.append_arguments_delta(&item_id, delta);
        if input_delta.is_empty() {
            return false;
        }
        if let Some(object) = event.as_object_mut() {
            object.insert(
                "type".into(),
                Value::String("response.custom_tool_call_input.delta".into()),
            );
            object.insert("delta".into(), Value::String(input_delta));
        }
        return true;
    }

    let Some(arguments) = event.get("arguments").and_then(Value::as_str) else {
        return false;
    };
    let input_text = custom_tool_input_from_chat_arguments(&Value::String(arguments.to_owned()));
    input_delta_tracker.complete_arguments(&item_id, arguments);
    if let Some(object) = event.as_object_mut() {
        object.insert(
            "type".into(),
            Value::String("response.custom_tool_call_input.done".into()),
        );
        object.insert("input".into(), Value::String(input_text));
        object.remove("arguments");
    }
    true
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StreamRestorer {
    restoration: Restoration,
    custom_tool_item_ids: HashSet<String>,
    input_delta_tracker: CustomToolInputDeltaTracker,
}

impl StreamRestorer {
    pub(crate) fn new(request: &Value) -> Self {
        Self {
            restoration: Restoration::from_request(request),
            ..Self::default()
        }
    }

    /// Normalize one Responses stream event in place. Returns false when the
    /// event has no custom-tool input delta left to emit and must be dropped.
    pub(crate) fn normalize_event(&mut self, event: &mut Value) -> bool {
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if matches!(
            event_type.as_str(),
            "response.output_item.added" | "response.output_item.done"
        ) {
            if let Some(item) = event
                .as_object_mut()
                .and_then(|object| object.get_mut("item"))
            {
                let original = std::mem::take(item);
                *item = self.restoration.restore_item(original, false);
                if item.get("type").and_then(Value::as_str) == Some("custom_tool_call") {
                    if let Some(item_id) = stream_output_item_key(item) {
                        self.custom_tool_item_ids.insert(item_id);
                    }
                }
            }
            return true;
        }
        if matches!(
            event_type.as_str(),
            "response.function_call_arguments.delta" | "response.function_call_arguments.done"
        ) {
            return normalize_custom_tool_input_event(
                event,
                &self.custom_tool_item_ids,
                &mut self.input_delta_tracker,
            );
        }
        if let Some(response) = event
            .as_object_mut()
            .and_then(|object| object.get_mut("response"))
            .filter(|response| !response.is_null())
        {
            self.restoration
                .restore_response_with_normalization(response, false);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request_with_codex_registry() -> Value {
        json!({
            "model": "chat",
            "input": [
                {
                    "type": "additional_tools",
                    "tools": [
                        {
                            "type": "namespace",
                            "name": "functions",
                            "tools": [{"type": "custom", "name": "exec"}]
                        },
                        {"type": "tool_search", "execution": "client"}
                    ]
                },
                {"role": "user", "content": "animate"}
            ]
        })
    }

    #[test]
    fn restores_codex_exec_and_tool_search_after_followup() {
        let restoration = Restoration::from_request(&request_with_codex_registry());
        let mut payload = json!({
            "status": "completed",
            "output": [
                {
                    "type": "function_call",
                    "name": "exec",
                    "call_id": "run",
                    "arguments": "{\"input\":\"text(42)\"}"
                },
                {
                    "type": "function_call",
                    "name": "tool_search",
                    "call_id": "lookup",
                    "arguments": "{}"
                }
            ]
        });

        restoration.restore_response(&mut payload);

        assert_eq!(
            payload["output"],
            json!([
                {
                    "type": "custom_tool_call",
                    "name": "exec",
                    "call_id": "run",
                    "input": "text(42)",
                    "status": "completed",
                    "namespace": "functions"
                },
                {
                    "type": "tool_search_call",
                    "id": "lookup",
                    "call_id": "lookup",
                    "arguments": {},
                    "execution": "client",
                    "status": "completed"
                }
            ])
        );
    }

    #[test]
    fn custom_tool_restore_matches_ids_inputs_status_and_patch_rules() {
        let names = HashSet::from(["exec".to_owned(), "apply_patch".to_owned()]);
        let patch = "*** Begin Patch\n*** Update File: example.txt\n@@\n-before\n+after /**/\n*** End Patch";
        let restored = restore_custom_tool_call(
            json!({
                "type": "function_call",
                "id": "fc_exec",
                "call_id": "call_exec",
                "name": "exec",
                "arguments": json!({"input": patch}).to_string(),
                "status": "completed"
            }),
            &names,
            true,
        );
        assert_eq!(restored["type"], "custom_tool_call");
        assert_eq!(restored["id"], "ctc_exec");
        assert_eq!(
            restored["input"],
            format!(
                "text(await tools.apply_patch({quoted}));",
                quoted = python_json_string(patch)
            )
        );
        assert!(restored.get("arguments").is_none());

        let stream_raw = restore_custom_tool_call(
            json!({
                "type": "function_call",
                "id": "ctc_patch",
                "name": "apply_patch",
                "input": patch,
                "arguments": "ignored",
                "status": null
            }),
            &names,
            false,
        );
        assert_eq!(stream_raw["id"], "ctc_patch");
        assert_eq!(stream_raw["input"], patch);
        assert_eq!(stream_raw["status"], "completed");
        assert!(stream_raw.get("arguments").is_none());

        let fallback = restore_custom_tool_call(
            json!({"type":"function_call","id":7,"name":"apply_patch","arguments":{"raw":1.5,"unicode":"中文"}}),
            &names,
            false,
        );
        assert_eq!(fallback["id"], 7);
        assert_eq!(fallback["input"], "{\"raw\": 1.5, \"unicode\": \"中文\"}");
        assert_eq!(fallback["status"], "completed");

        let javascript = "text(await tools.exec_command({\"cmd\":\"pwd\"}));";
        let unchanged = normalize_exec_custom_tool_input(&Value::String(javascript.into()));
        assert_eq!(unchanged, javascript);
        let partial = "*** Begin Patch\n*** Update File: example.txt";
        assert_eq!(
            normalize_exec_custom_tool_input(&Value::String(partial.into())),
            partial
        );
    }

    #[test]
    fn namespace_and_custom_maps_read_every_codex_carrier_in_original_order() {
        let request = json!({
            "tools": [
                {"type":"namespace","name":"top","tools":[
                    {"type":"function","function":{"name":"shared"}},
                    {"type":"custom","name":"custom_top"},
                    {"type":"function","name":"bare"}
                ]},
                {"type":"function","name":"explicit","x-young-router-responses-namespace":"explicit_ns"},
                {"type":"function","name":"flagged","x-young-router-responses-custom-tool":true},
                {"type":"function","name":"bad name"}
            ],
            "input": [
                {"type":"additional_tools","tools":[
                    {"type":"namespace","name":"later","tools":[
                        {"type":"function","name":"shared"},
                        {"type":"custom","name":"custom_later"}
                    ]}
                ]},
                {"nested":{"type":"tool_search_output","tools":[
                    {"type":"namespace","name":"searched","tools":[{"type":"custom","name":"exec"}]}
                ]}}
            ]
        });
        let restoration = Restoration::from_request(&request);
        assert_eq!(restoration.namespace_by_name["shared"], "later");
        assert_eq!(restoration.namespace_by_name["custom_top"], "top");
        assert_eq!(restoration.namespace_by_name["bare"], "top");
        assert_eq!(restoration.namespace_by_name["explicit"], "explicit_ns");
        assert_eq!(restoration.namespace_by_name["exec"], "searched");
        assert_eq!(restoration.namespace_by_name["custom_later"], "later");
        assert!(restoration.custom_tool_names.contains("custom_top"));
        assert!(restoration.custom_tool_names.contains("custom_later"));
        assert!(restoration.custom_tool_names.contains("flagged"));
        assert!(restoration.custom_tool_names.contains("exec"));
        assert!(!restoration.custom_tool_names.contains("bad name"));
    }

    #[test]
    fn existing_namespace_is_not_overwritten_even_when_empty() {
        let restoration = Restoration::from_request(&json!({
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"run"}
            ]}]
        }));
        let empty = restoration.restore_item(
            json!({"type":"function_call","name":"run","namespace":""}),
            false,
        );
        assert_eq!(empty["namespace"], "");
        let missing = restoration.restore_item(json!({"type":"function_call","name":"run"}), false);
        assert_eq!(missing["namespace"], "functions");
    }

    #[test]
    fn tool_search_conversion_handles_defaults_created_by_and_raw_arguments() {
        let defaults = tool_search_call_from_function_call(json!({
            "type":"function_call",
            "name":"tool_search",
            "arguments":"not json"
        }));
        assert_eq!(
            defaults,
            json!({
                "id":"",
                "type":"tool_search_call",
                "call_id":"",
                "arguments":"not json",
                "execution":"client",
                "status":"completed"
            })
        );
        let converted = tool_search_call_from_function_call(json!({
            "type":"function_call",
            "id":"call_search",
            "name":"tool_search",
            "arguments":"{\"query\":\"spawn agent\",\"limit\":8}",
            "status":"incomplete",
            "created_by":{"id":"user"}
        }));
        assert_eq!(converted["id"], "call_search");
        assert_eq!(converted["call_id"], "call_search");
        assert_eq!(
            converted["arguments"],
            json!({"query":"spawn agent","limit":8})
        );
        assert_eq!(converted["status"], "incomplete");
        assert_eq!(converted["created_by"], json!({"id":"user"}));
        let invalid_status = tool_search_call_from_function_call(json!({
            "type":"function_call","name":"tool_search","status":"failed"
        }));
        assert_eq!(invalid_status["status"], "completed");
    }

    #[test]
    fn stream_restorer_converts_exec_arguments_into_custom_input_events() {
        let request = json!({
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"custom","name":"exec"}
            ]}]
        });
        let patch = "*** Begin Patch\n*** Update File: example.txt\n*** End Patch";
        let arguments = json!({"input": patch}).to_string();
        let mut restorer = StreamRestorer::new(&request);

        let mut added = json!({
            "type":"response.output_item.added",
            "item":{
                "type":"function_call","id":"fc_exec","call_id":"call_exec",
                "name":"exec","arguments":"","status":"in_progress"
            }
        });
        assert!(restorer.normalize_event(&mut added));
        assert_eq!(added["item"]["type"], "custom_tool_call");
        assert_eq!(added["item"]["id"], "ctc_exec");
        assert_eq!(added["item"]["namespace"], "functions");

        let split = arguments.len() / 2;
        let mut first = json!({
            "type":"response.function_call_arguments.delta",
            "item_id":"fc_exec","delta":&arguments[..split]
        });
        assert!(restorer.normalize_event(&mut first));
        assert_eq!(first["type"], "response.custom_tool_call_input.delta");
        assert_eq!(first["item_id"], "ctc_exec");
        assert_eq!(
            first["delta"],
            &patch[..first["delta"].as_str().unwrap().len()]
        );

        let emitted = first["delta"].as_str().unwrap().to_owned();
        let mut second = json!({
            "type":"response.function_call_arguments.delta",
            "item_id":"fc_exec","delta":&arguments[split..]
        });
        assert!(restorer.normalize_event(&mut second));
        assert_eq!(
            format!("{}{}", emitted, second["delta"].as_str().unwrap()),
            patch
        );

        let mut done = json!({
            "type":"response.function_call_arguments.done",
            "item_id":"fc_exec","arguments":arguments
        });
        assert!(restorer.normalize_event(&mut done));
        assert_eq!(done["type"], "response.custom_tool_call_input.done");
        assert_eq!(done["input"], patch);
        assert!(done.get("arguments").is_none());
    }

    #[test]
    fn stream_restorer_handles_partial_escapes_unicode_and_changed_arguments() {
        let mut tracker = CustomToolInputDeltaTracker::default();
        let item_id = "ctc_exec";
        let first = tracker.append_arguments_delta(item_id, "{\"input\":\"你\\n");
        assert_eq!(first, "你\n");
        let second = tracker.append_arguments_delta(item_id, "ok\\u0021\"}");
        assert_eq!(second, "ok!");
        assert_eq!(
            custom_tool_input_from_chat_arguments(&Value::String(
                "{\"input\":\"你\\u0021\"}".into()
            )),
            "你!"
        );
        let restarted = tracker.complete_arguments(item_id, "{\"input\":\"new\"}");
        assert_eq!(restarted, "new");
    }

    #[test]
    fn stream_restorer_restores_item_and_terminal_event_shapes() {
        let mut restorer = StreamRestorer::new(&request_with_codex_registry());
        let mut added = json!({
            "type":"response.output_item.added",
            "item":{"type":"function_call","id":"fc_exec","name":"exec","arguments":"{\"input\":\"raw\"}"}
        });
        restorer.normalize_event(&mut added);
        assert_eq!(added["item"]["type"], "custom_tool_call");
        assert_eq!(added["item"]["id"], "ctc_exec");
        assert_eq!(added["item"]["input"], "raw");
        assert_eq!(added["item"]["namespace"], "functions");

        let mut completed = json!({
            "type":"response.completed",
            "response":{"status":"completed","output":[
                {"type":"function_call","id":"search","name":"tool_search","arguments":"{\"q\":\"x\"}"}
            ]}
        });
        restorer.normalize_event(&mut completed);
        assert_eq!(
            completed["response"]["output"][0]["type"],
            "tool_search_call"
        );
        assert_eq!(
            completed["response"]["output"][0]["arguments"],
            json!({"q":"x"})
        );
    }

    #[test]
    fn response_without_output_and_unrelated_items_are_untouched() {
        let restoration = Restoration::from_request(&request_with_codex_registry());
        let mut no_output = json!({"status":"completed"});
        restoration.restore_response(&mut no_output);
        assert_eq!(no_output, json!({"status":"completed"}));
        let mut output = json!({"output":[{"type":"custom_tool_call","name":"other"}]});
        restoration.restore_response(&mut output);
        assert_eq!(
            output["output"][0],
            json!({"type":"custom_tool_call","name":"other"})
        );
    }
}
