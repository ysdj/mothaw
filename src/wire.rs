use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
struct ToolSpec {
    namespace: Option<String>,
    custom: bool,
}

/// The flat names sent to Chat or Messages are interpreted only against the
/// declarations in this request. A function named `apply_patch` is still an
/// ordinary function unless the caller declared it as a custom tool.
#[derive(Clone, Debug, Default)]
pub struct ToolMap {
    tools: HashMap<String, ToolSpec>,
}
impl ToolMap {
    pub fn new(declarations: &Value) -> Self {
        let mut map = Self::default();
        fn add(map: &mut ToolMap, tool: &Value, namespace: Option<&str>) {
            if tool["type"] == "namespace" {
                let namespace = tool["name"].as_str().filter(|s| !s.is_empty());
                for child in tool["tools"].as_array().into_iter().flatten() {
                    add(map, child, namespace);
                }
            } else if tool["type"] == "function" || tool["type"] == "custom" {
                let name = tool["name"]
                    .as_str()
                    .or_else(|| tool["function"]["name"].as_str());
                if let Some(name) = name.filter(|s| !s.is_empty()) {
                    map.tools
                        .entry(name.to_owned())
                        .or_insert_with(|| ToolSpec {
                            namespace: namespace.map(str::to_owned),
                            custom: tool["type"] == "custom",
                        });
                }
            }
        }
        for tool in declarations.as_array().into_iter().flatten() {
            add(&mut map, tool, None);
        }
        map
    }

    fn name<'a>(&'a self, name: &'a str) -> &'a str {
        if self.tools.contains_key(name) {
            return name;
        }
        let mut rest = name;
        while let Some((_, suffix)) = rest.split_once("__") {
            if self.tools.contains_key(suffix) {
                return suffix;
            }
            rest = suffix;
        }
        name
    }

    pub fn is_custom(&self, name: &str) -> bool {
        self.tools.get(self.name(name)).is_some_and(|s| s.custom)
    }

    pub fn restore_item(&self, item: &mut Value) {
        if item["type"] != "function_call" {
            return;
        }
        let Some(name) = item["name"].as_str().map(str::to_owned) else {
            return;
        };
        let canonical = self.name(&name);
        let Some(spec) = self.tools.get(canonical) else {
            return;
        };
        item["name"] = canonical.into();
        if let Some(namespace) = &spec.namespace {
            item["namespace"] = namespace.clone().into();
        }
        if spec.custom {
            item["type"] = "custom_tool_call".into();
            let obj = item.as_object_mut().expect("tool item is an object");
            let args = obj.remove("arguments").unwrap_or_default();
            obj.insert("input".into(), custom_input(&args).into());
            if let Some(id) = obj.get("id").and_then(Value::as_str) {
                let suffix = id
                    .strip_prefix("fc_")
                    .or_else(|| id.strip_prefix("ctc_"))
                    .unwrap_or(id);
                obj.insert("id".into(), format!("ctc_{suffix}").into());
            } else {
                obj.insert(
                    "id".into(),
                    format!("ctc_{}", uuid::Uuid::new_v4().simple()).into(),
                );
            }
        }
    }

    pub fn restore_response(&self, response: &mut Value) {
        if let Some(output) = response["output"].as_array_mut() {
            for item in output {
                self.restore_item(item);
            }
        }
    }
}

pub fn custom_input(arguments: &Value) -> String {
    let parsed = if let Some(s) = arguments.as_str() {
        serde_json::from_str::<Value>(s).unwrap_or_else(|_| arguments.clone())
    } else {
        arguments.clone()
    };
    if let Some(input) = parsed["input"].as_str() {
        input.to_owned()
    } else if let Some(s) = arguments.as_str() {
        s.to_owned()
    } else if arguments.is_null() {
        String::new()
    } else {
        arguments.to_string()
    }
}

fn flatten_responses_tools(tools: &mut Vec<Value>) {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for tool in std::mem::take(tools) {
        let children = if tool["type"] == "namespace" {
            tool["tools"].as_array().cloned().unwrap_or_default()
        } else {
            vec![tool]
        };
        for child in children {
            if child["type"] == "function" || child["type"] == "custom" {
                let name = child["name"]
                    .as_str()
                    .or_else(|| child["function"]["name"].as_str());
                if name.is_some_and(|n| !n.is_empty() && seen.insert(n.to_owned())) {
                    result.push(child);
                }
            } else if child["type"] != "namespace" {
                result.push(child);
            }
        }
    }
    *tools = result;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    Chat,
    Responses,
    Messages,
    Images,
}
impl Wire {
    pub fn endpoint(self, base: &str) -> String {
        let operation = match self {
            Self::Chat => "chat/completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
            Self::Images => "images/generations",
        };
        endpoint_for(base, operation)
    }
}

const KNOWN_API_ENDPOINT_SUFFIXES: &[&[&str]] = &[
    &["v1", "chat", "completions"],
    &["v1", "images", "generations"],
    &["v1", "completions"],
    &["v1", "responses"],
    &["v1", "messages"],
    &["v1", "models"],
    &["chat", "completions"],
    &["images", "generations"],
    &["completions"],
    &["responses"],
    &["messages"],
    &["models"],
];
const BASE_URL_WIRE_SUFFIXES: &[&str] = &["v1", "anthropic", "openai"];

/// The upstream base identity shared by routes that point at one service.
/// Configured bases, full endpoint spellings, and surface-specific URLs all
/// reduce to the same value; service path prefixes remain distinct.
pub(crate) fn canonical_base_url(value: &str) -> String {
    let mut text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    let resolved;
    if let Some(reference) = text.strip_prefix("os.environ/") {
        let variable = reference.trim();
        if variable.is_empty() {
            return String::new();
        }
        match std::env::var(variable) {
            Ok(value) if !value.trim().is_empty() => {
                resolved = value;
                text = resolved.trim();
            }
            _ => return format!("os.environ/{variable}"),
        }
    }
    let parse = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let Ok(url) = reqwest::Url::parse(&parse) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return String::new();
    }
    let mut parts: Vec<&str> = url
        .path()
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let lowered: Vec<String> = parts.iter().map(|part| part.to_ascii_lowercase()).collect();
    if let Some(suffix) = KNOWN_API_ENDPOINT_SUFFIXES.iter().find(|suffix| {
        lowered.len() >= suffix.len()
            && lowered[lowered.len() - suffix.len()..]
                .iter()
                .map(String::as_str)
                .eq(suffix.iter().copied())
    }) {
        parts.truncate(parts.len().saturating_sub(suffix.len()));
    }
    while parts.last().is_some_and(|part| {
        BASE_URL_WIRE_SUFFIXES
            .iter()
            .any(|suffix| part.eq_ignore_ascii_case(suffix))
    }) {
        parts.pop();
    }
    let origin = url.origin().ascii_serialization();
    if parts.is_empty() {
        origin
    } else {
        format!("{origin}/{}", parts.join("/"))
    }
}

pub(crate) fn realtime_url(base: &str, model: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(base).ok()?;
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || model.is_empty()
    {
        return None;
    }
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return None,
    };
    let mut url = if url.path().trim_end_matches('/').ends_with("/realtime") {
        reqwest::Url::parse(url.as_str().trim_end_matches('/')).ok()?
    } else {
        reqwest::Url::parse(&endpoint_for(url.as_str(), "realtime")).ok()?
    };
    if model == "gpt-realtime-translate" {
        url.path_segments_mut().ok()?.push("translations");
    }
    url.set_scheme(scheme).ok()?;
    url.query_pairs_mut().append_pair("model", model);
    Some(url)
}

pub fn endpoint_for(base: &str, operation: &str) -> String {
    const SUFFIXES: [&str; 18] = [
        "/chat/completions",
        "/completions",
        "/embeddings",
        "/moderations",
        "/rerank",
        "/messages/count_tokens",
        "/messages",
        "/responses/compact",
        "/responses",
        "/models",
        "/images/generations",
        "/images/edits",
        "/images/variations",
        "/audio/transcriptions",
        "/audio/translations",
        "/audio/speech",
        "/audio/generations",
        "/videos",
    ];
    let base = base.trim_end_matches('/');
    let path = base
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
        .unwrap_or("");
    if let Ok(url) = reqwest::Url::parse(base)
        && matches!(
            url.host_str(),
            Some("api.deepseek.com" | "api.minimax.io" | "api.minimax.cn" | "api.minimaxi.com")
        )
        && matches!(
            path.to_ascii_lowercase().as_str(),
            "" | "/v1"
                | "/anthropic"
                | "/anthropic/v1"
                | "/chat/completions"
                | "/v1/chat/completions"
                | "/messages"
                | "/v1/messages"
                | "/anthropic/v1/messages"
                | "/responses"
                | "/v1/responses"
        )
        && matches!(
            operation,
            "messages" | "messages/count_tokens" | "chat/completions" | "responses"
        )
    {
        let origin = url.origin().ascii_serialization();
        let prefix = if operation.starts_with("messages") {
            "/anthropic/v1"
        } else {
            "/v1"
        };
        return format!("{origin}{prefix}/{operation}");
    }
    if let Some(suffix) = SUFFIXES.iter().find(|suffix| path.ends_with(**suffix)) {
        let root = &base[..base.len() - suffix.len()];
        format!("{root}/{operation}")
    } else if path.ends_with("/v1") {
        format!("{base}/{operation}")
    } else {
        format!("{base}/v1/{operation}")
    }
}

pub fn apply_effort_default(body: &mut Value, wire: Wire, level: &str) {
    if !body["reasoning_effort"].is_null()
        || !body["reasoning"]["effort"].is_null()
        || !body["output_config"]["effort"].is_null()
    {
        return;
    }
    let Some(fields) = body.as_object_mut() else {
        return;
    };
    let field = match wire {
        Wire::Responses => "reasoning",
        Wire::Messages => "output_config",
        Wire::Chat => {
            fields.insert("reasoning_effort".into(), level.into());
            return;
        }
        Wire::Images => return,
    };
    let value = fields.entry(field).or_insert(Value::Null);
    if value.is_null() {
        *value = json!({});
    }
    if let Some(config) = value.as_object_mut() {
        config.insert("effort".into(), level.into());
    }
}

// Chat nests schema metadata under json_schema; Responses flattens it into text.format.
fn move_format(o: &mut serde_json::Map<String, Value>, src: Wire, dst: Wire) {
    let mut format = match src {
        Wire::Chat => {
            let Some(mut f) = o.remove("response_format") else {
                return;
            };
            if f["type"] == "json_schema" && f["json_schema"].is_object() {
                f = f["json_schema"].take();
                f["type"] = "json_schema".into();
            }
            f
        }
        Wire::Responses | Wire::Messages => {
            let key = if src == Wire::Responses {
                "text"
            } else {
                "output_config"
            };
            let Some(f) = o
                .get_mut(key)
                .and_then(Value::as_object_mut)
                .and_then(|obj| obj.remove("format"))
            else {
                return;
            };
            if o[key].as_object().is_some_and(|obj| obj.is_empty()) {
                o.remove(key);
            }
            f
        }
        Wire::Images => return,
    };
    if dst == Wire::Chat {
        if format["type"] == "json_schema"
            && let Some(obj) = format.as_object_mut()
        {
            obj.remove("type");
            obj.entry("name").or_insert(json!("response"));
            format = json!({"type":"json_schema","json_schema":format});
        }
        o.insert("response_format".into(), format);
    } else {
        let key = if dst == Wire::Responses {
            "text"
        } else {
            "output_config"
        };
        if dst == Wire::Messages && format["type"] == "json_schema" {
            format = json!({"type":"json_schema","schema":format["schema"]});
        }
        if let Some(obj) = o.entry(key).or_insert_with(|| json!({})).as_object_mut() {
            obj.insert("format".into(), format);
        }
    }
}

fn instruction_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn responses_instruction_uses_input(model: &str) -> bool {
    let name = model.rsplit('/').next().unwrap_or(model);
    let Some(version) = name
        .strip_prefix("gpt-")
        .and_then(|name| name.split('-').next())
    else {
        return false;
    };
    let Some((major, minor)) = version.split_once('.') else {
        return false;
    };
    let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
        return false;
    };
    major > 6 || (major == 6 && minor >= 2)
}

/// Keep complete eight-block spans stable as a Claude transcript grows.
pub(crate) fn group_cached_text_history(body: &mut Value, model: &str) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let [message] = messages.as_mut_slice() else {
        return;
    };
    if message["role"] != "user" || message.as_object().is_none_or(|m| m.len() != 2) {
        return;
    }
    let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    if blocks.len() <= 20
        || !model
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .find(|part| !part.is_empty())
            .is_some_and(|part| part.eq_ignore_ascii_case("claude"))
    {
        return;
    }
    let mut marks = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if block["type"] != "text" || !block["text"].is_string() {
            return;
        }
        if !block["cache_control"].is_null() {
            marks.push(index);
        }
    }
    let [first, second] = marks.as_slice() else {
        return;
    };
    if *second != first + 1 || blocks.len() - first > 20 {
        return;
    }
    let boundary = first / 8 * 8;
    if boundary == 0 {
        return;
    }
    let tail = blocks.split_off(boundary);
    let mut prefix = std::mem::take(blocks).into_iter();
    let user_message = |content: Vec<Value>| {
        let mut message = json!({"role":"user"});
        message["content"] = Value::Array(content);
        message
    };
    messages.clear();
    while prefix.len() > 0 {
        messages.push(user_message(prefix.by_ref().take(8).collect()));
    }
    messages.push(user_message(tail));
}

pub fn translate(body: &Value, src: Wire, dst: Wire, model: &str) -> Value {
    if src == dst || src == Wire::Images || dst == Wire::Images {
        let mut b = body.clone();
        if let Some(o) = b.as_object_mut() {
            o.insert("model".into(), model.into());
        }
        return b;
    }
    if src != Wire::Chat && dst != Wire::Chat {
        let mut chat = translate(body, src, Wire::Chat, model);
        if src == Wire::Messages && dst == Wire::Responses {
            // Responses uses reasoning.effort instead of Anthropic's thinking config.
            if chat["thinking"]["type"] == "disabled" {
                apply_effort_default(&mut chat, Wire::Chat, "none");
            }
            if let Some(fields) = chat.as_object_mut() {
                fields.remove("thinking");
            }
        }
        return translate(&chat, Wire::Chat, dst, model);
    }
    let tool_map = ToolMap::new(&body["tools"]);
    let mut b = body.clone();
    if src == Wire::Messages
        && dst != Wire::Messages
        && let Some(o) = b.as_object_mut()
    {
        // Claude Code's auto-mode metadata is Anthropic Messages-specific:
        // context_management uses Claude's edits object, and safeguards asks
        // Anthropic for server-side review. Bridged upstreams reject these
        // fields. Without them Claude Code sees no server verdict and falls
        // back to its local classifier.
        o.remove("context_management");
        o.remove("safeguards");
    }
    if src == Wire::Responses && dst == Wire::Chat {
        crate::responses_bridge::prepare_chat_bridge(&mut b);
    }
    let Some(o) = b.as_object_mut() else { return b };
    o.insert("model".into(), model.into());
    if dst == Wire::Responses {
        // The Responses API has no stop-sequence parameter. Claude Code's
        // auto-mode classifier sends stop_sequences, which Messages→Chat
        // first turns into Chat's `stop`.
        o.remove("stop");
    }
    // Chat servers opt into the final usage-only frame. Native Chat requests
    // keep the caller's own choice; other protocols carry usage by default.
    if dst == Wire::Chat && body["stream"] == true {
        o.insert("stream_options".into(), json!({"include_usage":true}));
    } else {
        o.remove("stream_options");
    }
    move_format(o, src, dst);
    let (source, target) = match (src, dst) {
        (Wire::Chat, Wire::Responses) => (None, Some("reasoning")),
        (Wire::Chat, Wire::Messages) => (None, Some("output_config")),
        (Wire::Responses, Wire::Chat) => (Some("reasoning"), None),
        (Wire::Messages, Wire::Chat) => (Some("output_config"), None),
        _ => unreachable!(),
    };
    let effort = match source {
        Some(field) => o
            .get_mut(field)
            .and_then(Value::as_object_mut)
            .and_then(|v| v.remove("effort")),
        None => o.remove("reasoning_effort"),
    };
    if let Some(field) = source
        && o.get(field)
            .and_then(Value::as_object)
            .is_some_and(|v| v.is_empty())
    {
        o.remove(field);
    }
    if let Some(effort) = effort.filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) {
        if let Some(field) = target {
            let value = o.entry(field).or_insert_with(|| json!({}));
            if let Some(fields) = value.as_object_mut() {
                fields.entry("effort").or_insert(effort);
            }
        } else {
            o.entry("reasoning_effort").or_insert(effort);
        }
    }
    if src == Wire::Responses
        && let Some(tools) = o.get_mut("tools").and_then(Value::as_array_mut)
    {
        flatten_responses_tools(tools);
    }
    if let Some(tools) = o.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let mut f = match src {
                Wire::Chat if tool["type"] == "function" => tool["function"].clone(),
                Wire::Responses if tool["type"] == "function" && tool["function"].is_object() => {
                    tool["function"].clone()
                }
                Wire::Responses if tool["type"] == "function" => tool.clone(),
                Wire::Responses if tool["type"] == "custom" => {
                    let name = tool["name"].as_str().unwrap_or("");
                    if name.is_empty() {
                        continue;
                    }
                    let parameters = if tool["parameters"].is_object() {
                        tool["parameters"].clone()
                    } else {
                        json!({"type":"object","properties":{"input":{"type":"string","description":"Raw custom tool input."}},"required":["input"],"additionalProperties":false})
                    };
                    {
                        let mut converted = json!({"name":name,"parameters":parameters});
                        if let Some(description) = tool["description"].as_str()
                            && !description.is_empty()
                        {
                            converted["description"] = description.into();
                        }
                        converted
                    }
                }
                Wire::Messages if tool["input_schema"].is_object() => tool.clone(),
                _ => continue,
            };
            if let Some(obj) = f.as_object_mut() {
                // Messages tool discovery does not provide a hosted Responses search tool.
                if src == Wire::Messages {
                    obj.remove("defer_loading");
                }
                obj.remove("type");
                if let Some(schema) = obj.remove("input_schema") {
                    obj.insert("parameters".into(), schema);
                }
                match dst {
                    Wire::Chat => *tool = json!({"type":"function","function":f}),
                    Wire::Responses => {
                        obj.remove("cache_control");
                        f["type"] = "function".into();
                        *tool = f
                    }
                    Wire::Messages => {
                        if let Some(schema) = obj.remove("parameters") {
                            obj.insert("input_schema".into(), schema);
                        }
                        if !tool["cache_control"].is_null() {
                            obj.insert("cache_control".into(), tool["cache_control"].clone());
                        }
                        *tool = f
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(choice) = o.get_mut("tool_choice") {
        let name = choice["function"]["name"]
            .as_str()
            .or_else(|| choice["name"].as_str());
        if let Some(name) = name {
            let name = if src == Wire::Responses {
                tool_map.name(name)
            } else {
                name
            };
            *choice = match dst {
                Wire::Chat => json!({"type":"function","function":{"name":name}}),
                Wire::Messages => json!({"type":"tool","name":name}),
                _ => json!({"type":"function","name":name}),
            }
        } else if dst == Wire::Messages {
            *choice =
                json!({"type":if choice=="required"{"any"}else{choice.as_str().unwrap_or("auto")}})
        } else if src == Wire::Messages {
            *choice = if choice["type"] == "any" {
                "required".into()
            } else {
                choice["type"].clone()
            }
        }
    }
    match (src, dst) {
        (Wire::Chat, Wire::Responses) => {
            let messages = o
                .remove("messages")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let mut input = vec![];
            let mut instructions = String::new();
            for m in messages {
                let role = m["role"].as_str().unwrap_or("user");
                let content = m["content"].clone();
                if role == "system" || role == "developer" {
                    if responses_instruction_uses_input(model) {
                        input.push(json!({
                            "role":"developer",
                            "content":parts(content, dst, "system")
                        }));
                    } else {
                        if !instructions.is_empty() {
                            instructions.push('\n');
                        }
                        instructions.push_str(&instruction_text(&content));
                    }
                } else {
                    if role == "tool" {
                        input.push(json!({"type":"function_call_output","call_id":m["tool_call_id"],"output":parts(content,dst,"tool")}));
                        continue;
                    }
                    if !content.is_null() {
                        input.push(json!({"role":role,"content":parts(content,dst,role)}));
                    }
                    for call in m["tool_calls"].as_array().into_iter().flatten() {
                        input.push(json!({"type":"function_call","call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]}));
                    }
                }
            }
            o.insert("input".into(), input.into());
            if !instructions.trim().is_empty() {
                o.insert("instructions".into(), instructions.trim().into());
            }
            if let Some(v) = o
                .remove("max_tokens")
                .or_else(|| o.remove("max_completion_tokens"))
            {
                o.insert("max_output_tokens".into(), v);
            }
        }
        (Wire::Chat, Wire::Messages) => {
            let messages = o
                .remove("messages")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let mut native = Vec::new();
            let mut system = Vec::new();
            for message in messages {
                let role = message["role"].as_str().unwrap_or("user");
                let content = if role != "tool"
                    && message["content"].is_string()
                    && !message["cache_control"].is_null()
                {
                    json!([{"type":"text","text":message["content"],"cache_control":message["cache_control"]}])
                } else {
                    message["content"].clone()
                };
                if role == "system" || role == "developer" {
                    match parts(content, dst, "system") {
                        Value::String(s) => system.push(json!({"type":"text","text":s})),
                        Value::Array(blocks) => system.extend(blocks),
                        _ => {}
                    }
                } else {
                    if role == "tool" {
                        let mut result = json!({"type":"tool_result","tool_use_id":message["tool_call_id"],"content":content});
                        if !message["cache_control"].is_null() {
                            result["cache_control"] = message["cache_control"].clone();
                        }
                        native.push(json!({"role":"user","content":[result]}));
                        continue;
                    }
                    let mut content = parts(content, dst, role);
                    if let Some(calls) = message["tool_calls"].as_array() {
                        let mut blocks = match content {
                            Value::Array(a) => a,
                            Value::String(t) => vec![json!({"type":"text","text":t})],
                            _ => vec![],
                        };
                        for c in calls {
                            let f = &c["function"];
                            let input = serde_json::from_str::<Value>(
                                f["arguments"].as_str().unwrap_or(""),
                            )
                            .unwrap_or_else(|_| f["arguments"].clone());
                            let mut call = json!({"type":"tool_use","id":c["id"],"name":f["name"],"input":input});
                            if !c["cache_control"].is_null() {
                                call["cache_control"] = c["cache_control"].clone();
                            }
                            blocks.push(call);
                        }
                        content = blocks.into();
                    }
                    native.push(json!({"role":role,"content":content}));
                }
            }
            if !system.is_empty() {
                let system = if system.len() == 1
                    && system[0].as_object().is_some_and(|v| v.len() == 2)
                    && system[0]["type"] == "text"
                {
                    system[0]["text"].clone()
                } else {
                    system.into()
                };
                o.insert("system".into(), system);
            }
            o.insert("messages".into(), native.into());
            let max = o
                .remove("max_tokens")
                .or_else(|| o.remove("max_completion_tokens"))
                .unwrap_or(serde_json::json!(4096));
            o.insert("max_tokens".into(), max);
            if let Some(stop) = o.remove("stop") {
                o.insert(
                    "stop_sequences".into(),
                    if stop.is_string() {
                        json!([stop])
                    } else {
                        stop
                    },
                );
            }
        }
        (Wire::Responses, Wire::Chat) => {
            let input = match o.remove("input") {
                Some(Value::String(s)) => vec![serde_json::json!({"role":"user","content":s})],
                Some(Value::Array(items)) => items,
                _ => vec![],
            };
            let mut messages = vec![];
            if let Some(i) = o.remove("instructions") {
                messages.push(serde_json::json!({"role":"system","content":i}))
            }
            for i in input {
                match i["type"].as_str(){
                    Some("function_call"|"custom_tool_call")=>{
                        let arguments = if i["type"] == "custom_tool_call" {
                            let raw = i["input"].as_str().unwrap_or("");
                            let mut args = i["arguments"].as_object().cloned().unwrap_or_default();
                            args.insert("input".into(), raw.into());
                            Value::Object(args).to_string()
                        } else if let Some(raw) = i["arguments"].as_str() {
                            raw.to_owned()
                        } else {
                            i["arguments"].to_string()
                        };
                        let name = i["name"].as_str().map(|name| tool_map.name(name)).unwrap_or("");
                        let call=json!({"type":"function","id":i["call_id"],"function":{"name":name,"arguments":arguments}});
                        if let Some(calls)=messages.last_mut().and_then(|v|v.get_mut("tool_calls")).and_then(Value::as_array_mut){calls.push(call)}else{messages.push(json!({"role":"assistant","content":null,"tool_calls":[call]}))}
                    }
                    Some("function_call_output"|"custom_tool_call_output")=>messages.push(json!({"role":"tool","tool_call_id":i["call_id"],"content":parts(i["output"].clone(),dst,"tool")})),
                    Some("reasoning")=>{},
                    _=>messages.push(json!({"role":i["role"].as_str().unwrap_or("user"),"content":parts(i["content"].clone(),dst,"user")}))
                }
            }
            o.insert("messages".into(), messages.into());
            if let Some(v) = o.remove("max_output_tokens") {
                o.insert("max_tokens".into(), v);
            }
        }
        (Wire::Messages, Wire::Chat) => {
            let mut msgs = vec![];
            if let Some(sys) = o.remove("system") {
                msgs.push(json!({"role":"system","content":parts(sys,dst,"system")}));
            }
            if let Some(stop) = o.remove("stop_sequences") {
                o.insert("stop".into(), stop);
            }
            for m in o
                .remove("messages")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
            {
                let Some(blocks) = m["content"].as_array() else {
                    msgs.push(m);
                    continue;
                };
                let mut calls = vec![];
                let mut content = vec![];
                for block in blocks {
                    match block["type"].as_str(){Some("thinking" | "redacted_thinking")=>{},Some("tool_use")=>calls.push(json!({"type":"function","id":block["id"],"function":{"name":block["name"],"arguments":block["input"].to_string()}})),Some("tool_result")=>{if !content.is_empty(){msgs.push(json!({"role":m["role"],"content":parts(Value::Array(std::mem::take(&mut content)),dst,"user")}))}msgs.push(json!({"role":"tool","tool_call_id":block["tool_use_id"],"content":parts(block["content"].clone(),dst,"tool")}))},_=>content.push(block.clone())}
                }
                if !content.is_empty() || !calls.is_empty() {
                    let mut msg = json!({"role":m["role"],"content":if content.is_empty(){Value::Null}else{parts(content.into(),dst,"user")}});
                    if !calls.is_empty() {
                        msg["tool_calls"] = calls.into()
                    }
                    msgs.push(msg)
                }
            }
            o.insert("messages".into(), msgs.into());
        }
        _ => {}
    }
    b
}

fn parts(mut content: Value, dst: Wire, role: &str) -> Value {
    if let Some(blocks) = content.as_array_mut() {
        for b in blocks {
            if dst != Wire::Messages
                && b["type"] == "tool_reference"
                && let Some(name) = b["tool_name"].as_str()
            {
                *b = json!({"type":"text","text":format!("Available tool: {name}")});
            }
            match b["type"].as_str() {
                Some("text" | "input_text" | "output_text") => {
                    if dst == Wire::Responses
                        && let Some(fields) = b.as_object_mut()
                    {
                        fields.remove("cache_control");
                    }
                    b["type"] = if dst == Wire::Responses {
                        if role == "assistant" {
                            "output_text"
                        } else {
                            "input_text"
                        }
                    } else {
                        "text"
                    }
                    .into()
                }
                Some("input_image" | "image_url" | "image") => {
                    let src = &b["source"];
                    let url = if src["type"] == "base64" {
                        format!(
                            "data:{};base64,{}",
                            src["media_type"].as_str().unwrap_or(""),
                            src["data"].as_str().unwrap_or("")
                        )
                    } else {
                        src["url"]
                            .as_str()
                            .or_else(|| b["image_url"]["url"].as_str())
                            .or_else(|| b["image_url"].as_str())
                            .unwrap_or("")
                            .to_owned()
                    };
                    *b = match dst {
                        Wire::Responses => json!({"type":"input_image","image_url":url}),
                        Wire::Messages => {
                            if let Some((mime, data)) = url
                                .strip_prefix("data:")
                                .and_then(|s| s.split_once(";base64,"))
                            {
                                json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}})
                            } else {
                                json!({"type":"image","source":{"type":"url","url":url}})
                            }
                        }
                        _ => {
                            let mut image = json!({"type":"image_url","image_url":{"url":url}});
                            if let Some(detail) = b["detail"].as_str() {
                                image["image_url"]["detail"] = detail.into();
                            }
                            image
                        }
                    }
                }
                _ => {}
            }
        }
    }
    content
}
#[cfg(test)]
mod tests {
    #[test]
    fn realtime_translation_uses_its_own_upstream_endpoint() {
        for base in ["https://example.com/v1", "https://example.com/v1/realtime/"] {
            let url = super::realtime_url(base, "gpt-realtime-translate").unwrap();
            assert_eq!(
                url.as_str(),
                "wss://example.com/v1/realtime/translations?model=gpt-realtime-translate"
            );
            assert_eq!(
                super::realtime_url(base, "gpt-realtime-2.1")
                    .unwrap()
                    .path(),
                "/v1/realtime"
            );
        }
    }

    use super::*;
    use serde_json::json;
    #[test]
    fn cached_text_grouping_excludes_mixed_or_unmarked_histories() {
        let mut blocks: Vec<_> = (0..48)
            .map(|i| json!({"type":"text","text":i.to_string()}))
            .collect();
        for i in [44, 45] {
            blocks[i]["cache_control"] = json!({"type":"ephemeral"});
        }
        let request = json!({"messages":[{"role":"user","content":blocks}]});
        let check = |body: &Value, model: &str| {
            let mut result = body.clone();
            group_cached_text_history(&mut result, model);
            assert_eq!(&result, body);
        };
        check(&request, "not-claude");
        let model = "anthropic/claude-opus-5-5";
        let mut grouped = request.clone();
        group_cached_text_history(&mut grouped, model);
        assert_eq!(grouped["messages"].as_array().unwrap().len(), 6);
        check(&grouped, model);
        let mut distant = request.clone();
        distant["messages"][0]["content"]
            .as_array_mut()
            .unwrap()
            .extend_from_slice(&blocks[..24]);
        check(&distant, model);
        let mut separated = request.clone();
        separated["messages"][0]["content"]
            .as_array_mut()
            .unwrap()
            .swap(45, 46);
        check(&separated, model);
        for kind in ["image", "tool_result", "thinking"] {
            let mut mixed = request.clone();
            mixed["messages"][0]["content"][0]["type"] = json!(kind);
            check(&mixed, model);
        }
        for change in [
            json!({"role":"assistant"}),
            json!({"cache_control":{}}),
            json!({"content":&blocks[..20]}),
            json!({"content":&blocks[..45]}),
        ] {
            let mut other = request.clone();
            other["messages"][0]
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            check(&other, model);
        }
    }
    #[test]
    fn chat_to_responses_keeps_system_and_user() {
        let b = translate(
            &json!({"model":"public","messages":[{"role":"system","content":"rules"},{"role":"user","content":"hi"}],"max_tokens":8}),
            Wire::Chat,
            Wire::Responses,
            "upstream",
        );
        assert_eq!(b["model"], "upstream");
        assert_eq!(b["instructions"], "rules");
        assert_eq!(b["input"][0]["content"], "hi");
        assert_eq!(b["max_output_tokens"], 8);
    }
    #[test]
    fn gpt_62_and_newer_put_reusable_instructions_in_input() {
        let body = json!({
            "model":"public",
            "messages":[
                {"role":"system","content":"stable rules"},
                {"role":"user","content":"hi"}
            ]
        });
        for model in ["gpt-6.2", "openai/gpt-6.3-astra", "gpt-7.0"] {
            let responses = translate(&body, Wire::Chat, Wire::Responses, model);
            assert!(responses.get("instructions").is_none(), "{model}");
            assert_eq!(responses["input"][0]["role"], "developer", "{model}");
            assert_eq!(responses["input"][0]["content"], "stable rules", "{model}");
            assert_eq!(responses["input"][1]["role"], "user", "{model}");
        }
        let scoped = translate(
            &json!({
                "instructions":"turn-scoped",
                "messages":[{"role":"system","content":"stable rules"}]
            }),
            Wire::Chat,
            Wire::Responses,
            "gpt-6.3-astra",
        );
        assert_eq!(scoped["instructions"], "turn-scoped");
        assert_eq!(scoped["input"][0]["content"], "stable rules");
        let older = translate(&body, Wire::Chat, Wire::Responses, "gpt-6.1");
        assert_eq!(older["instructions"], "stable rules");
        assert_eq!(older["input"][0]["role"], "user");
    }
    #[test]
    fn messages_to_gpt_63_responses_puts_system_first_in_input() {
        let body = json!({
            "system":"stable rules",
            "messages":[{"role":"user","content":"hi"}]
        });
        let responses = translate(
            &body,
            Wire::Messages,
            Wire::Responses,
            "openai/gpt-6.3-astra",
        );
        assert!(responses.get("instructions").is_none());
        assert_eq!(responses["input"][0]["role"], "developer");
        assert_eq!(responses["input"][0]["content"], "stable rules");
        assert_eq!(responses["input"][1]["role"], "user");
    }
    #[test]
    fn converts_effort_to_the_destination_field() {
        let responses = translate(
            &json!({"reasoning":{"effort":"high"},"input":"hi"}),
            Wire::Responses,
            Wire::Messages,
            "upstream",
        );
        assert_eq!(responses["output_config"]["effort"], "high");
        assert!(responses.get("reasoning").is_none());
        assert!(responses.get("reasoning_effort").is_none());
        let chat = translate(
            &json!({"output_config":{"effort":"low"}}),
            Wire::Messages,
            Wire::Chat,
            "upstream",
        );
        assert_eq!(chat["reasoning_effort"], "low");
        assert!(chat.get("output_config").is_none());
    }
    #[test]
    fn same_wire_still_maps_upstream_model() {
        assert_eq!(
            translate(
                &json!({"model":"public","messages":[]}),
                Wire::Chat,
                Wire::Chat,
                "upstream"
            )["model"],
            "upstream"
        );
    }
    #[test]
    fn response_endpoint_respects_versioned_base() {
        assert_eq!(
            Wire::Responses.endpoint("https://relay/v1"),
            "https://relay/v1/responses"
        );
        assert_eq!(
            Wire::Messages.endpoint("https://relay/v1"),
            "https://relay/v1/messages"
        );
    }
    #[test]
    fn canonical_base_url_groups_configured_and_surface_endpoint_spellings() {
        for source in [
            "https://api.example.test",
            "api.example.test",
            "https://api.example.test/",
            "https://api.example.test/v1",
            "https://api.example.test/v1/",
            "https://api.example.test/v1/chat/completions",
            "https://api.example.test/v1/responses",
            "https://api.example.test/v1/messages",
            "https://api.example.test/v1/models",
            "https://api.example.test/anthropic",
            "https://api.example.test/anthropic/v1/messages",
            "https://api.example.test/openai/v1",
            "HTTPS://API.EXAMPLE.TEST:443/V1",
        ] {
            assert_eq!(
                canonical_base_url(source),
                "https://api.example.test",
                "{source}"
            );
        }
        assert_eq!(
            canonical_base_url("https://api.example.test/gateway/v1"),
            "https://api.example.test/gateway"
        );
        assert_eq!(
            canonical_base_url("https://api.example.test/gateway/v1/messages"),
            "https://api.example.test/gateway"
        );
        assert_eq!(
            canonical_base_url("https://api.example.test/Gateway/V1?x=1#fragment"),
            "https://api.example.test/Gateway"
        );
        assert_eq!(
            canonical_base_url("api.example.test/gateway/v1"),
            "https://api.example.test/gateway"
        );
        assert_eq!(
            canonical_base_url("http://127.0.0.1:8080/v1"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            canonical_base_url("http://api.example.test:80/v1"),
            "http://api.example.test"
        );
        assert_eq!(
            canonical_base_url("http://[::1]:8080/v1"),
            "http://[::1]:8080"
        );
        assert_eq!(
            canonical_base_url("https://api.example.test:8443/v1"),
            "https://api.example.test:8443"
        );
        assert_eq!(
            canonical_base_url("https://user:pass@api.example.test/v1"),
            "https://api.example.test"
        );
        assert_eq!(
            canonical_base_url("os.environ/UNSET_BASE_URL"),
            "os.environ/UNSET_BASE_URL"
        );
        const ENVIRONMENT: &str = "YOUNG_ROUTER_TEST_RESOLVED_BASE";
        unsafe { std::env::set_var(ENVIRONMENT, "http://127.0.0.1:9090/v1") };
        assert_eq!(
            canonical_base_url("os.environ/YOUNG_ROUTER_TEST_RESOLVED_BASE"),
            "http://127.0.0.1:9090"
        );
        unsafe { std::env::remove_var(ENVIRONMENT) };
        assert_eq!(canonical_base_url(""), "");
        assert_eq!(canonical_base_url("os.environ/"), "");
        assert_eq!(canonical_base_url("ftp://api.example.test/v1"), "");
        assert_eq!(
            canonical_base_url("https://api.example.test:invalid/v1"),
            ""
        );
    }
    #[test]
    fn documented_services_use_their_own_wire_roots() {
        for host in [
            "api.deepseek.com",
            "api.minimax.io",
            "api.minimax.cn",
            "api.minimaxi.com",
        ] {
            for path in [
                "",
                "/v1",
                "/anthropic",
                "/anthropic/v1",
                "/anthropic/v1/messages",
            ] {
                let base = format!("https://{host}{path}");
                assert_eq!(
                    endpoint_for(&base, "messages"),
                    format!("https://{host}/anthropic/v1/messages")
                );
                assert_eq!(
                    endpoint_for(&base, "chat/completions"),
                    format!("https://{host}/v1/chat/completions")
                );
            }
        }
        assert_eq!(
            endpoint_for("https://api.deepseek.com/custom/v1", "messages"),
            "https://api.deepseek.com/custom/v1/messages"
        );
        assert_eq!(
            endpoint_for("https://api.deepseek.com.example.test/v1", "messages"),
            "https://api.deepseek.com.example.test/v1/messages"
        );
    }
    #[test]
    fn anthropic_to_chat_preserves_system_and_token_limit() {
        let b = translate(
            &json!({"model":"public","system":"be useful","messages":[{"role":"user","content":"hi"}],"max_tokens":44}),
            Wire::Messages,
            Wire::Chat,
            "upstream",
        );
        assert_eq!(b["model"], "upstream");
        assert_eq!(b["messages"][0]["role"], "system");
        assert_eq!(b["messages"][0]["content"], "be useful");
        assert_eq!(b["max_tokens"], 44);
    }
    #[test]
    fn messages_to_responses_removes_cache_controls_from_wire_fields() {
        let body = json!({
            "model":"public",
            "max_tokens":64,
            "system":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral"}}],
            "tools":[{
                "name":"check",
                "input_schema":{"type":"object","properties":{"cache_control":{"type":"string"}}},
                "cache_control":{"type":"ephemeral"}
            }],
            "messages":[
                {"role":"user","content":[{"type":"text","text":"check","cache_control":{"type":"ephemeral"}}]},
                {"role":"assistant","content":[
                    {"type":"text","text":"checking","cache_control":{"type":"ephemeral"}},
                    {"type":"tool_use","id":"call_1","name":"check","input":{"cache_control":"argument"}}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":[{"type":"text","text":"done","cache_control":{"type":"ephemeral"}}]}]}
            ]
        });
        let responses = translate(&body, Wire::Messages, Wire::Responses, "upstream");
        assert_eq!(responses["instructions"], "rules");
        assert_eq!(responses["max_output_tokens"], 64);
        assert_eq!(responses["tools"][0]["type"], "function");
        assert!(responses["tools"][0].get("cache_control").is_none());
        assert_eq!(
            responses["tools"][0]["parameters"]["properties"]["cache_control"]["type"],
            "string"
        );
        assert_eq!(
            responses["input"][0]["content"][0],
            json!({"type":"input_text","text":"check"})
        );
        assert_eq!(
            responses["input"][1]["content"][0],
            json!({"type":"output_text","text":"checking"})
        );
        assert_eq!(responses["input"][2]["type"], "function_call");
        assert_eq!(responses["input"][2]["call_id"], "call_1");
        assert_eq!(
            responses["input"][2]["arguments"],
            r#"{"cache_control":"argument"}"#
        );
        assert_eq!(responses["input"][3]["type"], "function_call_output");
        assert_eq!(
            responses["input"][3]["output"][0],
            json!({"type":"input_text","text":"done"})
        );
        assert_eq!(
            translate(&body, Wire::Messages, Wire::Messages, "public"),
            body
        );
        let chat = translate(&body, Wire::Messages, Wire::Chat, "upstream");
        assert_eq!(
            chat["messages"][1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }
    #[test]
    fn messages_history_thinking_is_not_sent_to_other_protocols() {
        let body = json!({
            "model":"public","max_tokens":64,
            "messages":[
                {"role":"user","content":"check"},
                {"role":"assistant","content":[{"type":"thinking","thinking":"prior reasoning","signature":"signed"}]},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"prior reasoning","signature":"signed"},
                    {"type":"redacted_thinking","data":"opaque"},
                    {"type":"text","text":"checking"},
                    {"type":"tool_use","id":"call_1","name":"check","input":{"thinking":"argument"}}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
            ]
        });
        let chat = translate(&body, Wire::Messages, Wire::Chat, "upstream");
        assert_eq!(chat["messages"].as_array().unwrap().len(), 3);
        assert_eq!(
            chat["messages"][1]["content"],
            json!([{"type":"text","text":"checking"}])
        );
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["arguments"],
            r#"{"thinking":"argument"}"#
        );
        assert_eq!(chat["messages"][2]["content"], "done");
        let responses = translate(&body, Wire::Messages, Wire::Responses, "upstream");
        assert_eq!(responses["input"].as_array().unwrap().len(), 4);
        assert_eq!(
            responses["input"][1]["content"],
            json!([{"type":"output_text","text":"checking"}])
        );
        assert_eq!(responses["input"][2]["type"], "function_call");
        assert_eq!(
            responses["input"][2]["arguments"],
            r#"{"thinking":"argument"}"#
        );
        assert_eq!(responses["input"][3]["type"], "function_call_output");
        assert_eq!(responses["input"][3]["output"], "done");
        assert_eq!(
            translate(&body, Wire::Messages, Wire::Messages, "public"),
            body
        );
    }
    #[test]
    fn messages_tool_references_become_text_for_other_protocols() {
        let body = json!({
            "model":"public","max_tokens":64,
            "tools":[
                {"name":"ToolSearch","input_schema":{"type":"object"}},
                {"name":"SendMessage","input_schema":{"type":"object"},"defer_loading":true}
            ],
            "messages":[
                {"role":"user","content":"load messaging tools"},
                {"role":"assistant","content":[{"type":"tool_use","id":"search_1","name":"ToolSearch","input":{"query":"messaging"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"search_1","content":[
                    {"type":"text","text":"Loaded tools"},
                    {"type":"tool_reference","tool_name":"SendMessage"},
                    {"type":"tool_reference","tool_name":"mcp__desktop__inspect"}
                ]}]}
            ]
        });
        let chat = translate(&body, Wire::Messages, Wire::Chat, "upstream");
        assert_eq!(
            chat["messages"][2]["content"],
            json!([
                {"type":"text","text":"Loaded tools"},
                {"type":"text","text":"Available tool: SendMessage"},
                {"type":"text","text":"Available tool: mcp__desktop__inspect"}
            ])
        );
        let responses = translate(&body, Wire::Messages, Wire::Responses, "upstream");
        assert_eq!(
            responses["input"][2]["output"],
            json!([
                {"type":"input_text","text":"Loaded tools"},
                {"type":"input_text","text":"Available tool: SendMessage"},
                {"type":"input_text","text":"Available tool: mcp__desktop__inspect"}
            ])
        );
        assert_eq!(responses["tools"][1]["name"], "SendMessage");
        assert!(responses["tools"][1].get("defer_loading").is_none());
        assert_eq!(
            translate(&body, Wire::Messages, Wire::Messages, "public"),
            body
        );
    }
    #[test]
    fn messages_to_responses_uses_reasoning_instead_of_anthropic_thinking() {
        for (thinking, effort, expected) in [
            (json!({"type":"adaptive"}), Some("max"), Some("max")),
            (
                json!({"type":"enabled","budget_tokens":1024}),
                Some("high"),
                Some("high"),
            ),
            (json!({"type":"disabled"}), None, Some("none")),
            (json!({"type":"adaptive"}), None, None),
        ] {
            let mut body = json!({"model":"public","max_tokens":64,"thinking":thinking,"messages":[{"role":"user","content":"check"}]});
            if let Some(effort) = effort {
                body["output_config"] = json!({"effort":effort});
            }
            let responses = translate(&body, Wire::Messages, Wire::Responses, "upstream");
            assert!(responses.get("thinking").is_none());
            assert!(responses.get("output_config").is_none());
            assert_eq!(responses["reasoning"]["effort"].as_str(), expected);
            assert_eq!(
                translate(&body, Wire::Messages, Wire::Messages, "public"),
                body
            );
        }
    }
    #[test]
    fn messages_to_other_protocols_drop_anthropic_auto_mode_fields() {
        let body = json!({
            "model": "public",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "check"}],
            "context_management": {
                "edits": [{"type": "clear_thinking_20251015", "keep": "all"}]
            },
            "safeguards": [{
                "type": "dangerous_tool_use",
                "classifier_context": {"permission_mode": "auto"}
            }],
            "stop_sequences": ["</answer>"]
        });
        let chat = translate(&body, Wire::Messages, Wire::Chat, "upstream");
        assert!(chat.get("context_management").is_none());
        assert!(chat.get("safeguards").is_none());
        assert_eq!(chat["stop"], json!(["</answer>"]));
        let responses = translate(&body, Wire::Messages, Wire::Responses, "upstream");
        assert!(responses.get("context_management").is_none());
        assert!(responses.get("safeguards").is_none());
        assert!(responses.get("stop").is_none());
        assert!(responses.get("stop_sequences").is_none());
        assert_eq!(
            translate(&body, Wire::Messages, Wire::Messages, "public"),
            body
        );
    }
    #[test]
    fn responses_custom_tool_becomes_chat_function_with_raw_input_schema() {
        let b = translate(
            &json!({"tools":[{"type":"custom","name":"apply_patch","description":"raw","format":{"type":"text"}}],"input":[{"type":"custom_tool_call","call_id":"c1","name":"apply_patch","input":"*** Begin Patch"}]}),
            Wire::Responses,
            Wire::Chat,
            "upstream",
        );
        assert_eq!(b["tools"][0]["type"], "function");
        assert_eq!(b["tools"][0]["function"]["name"], "apply_patch");
        assert_eq!(b["messages"][0]["tool_calls"][0]["id"], "c1");
        assert!(
            b["messages"][0]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap()
                .contains("*** Begin Patch")
        );
    }
}
