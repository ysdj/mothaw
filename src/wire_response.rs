use crate::wire::{ToolMap, Wire};
use serde_json::{Value, json};

use Wire::*;
fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn usage_number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_i64()
                .filter(|value| *value >= 0)
                .map(|value| value as u64)
        })
        .or_else(|| {
            value
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.)
                .map(|value| value as u64)
        })
        .or_else(|| value.as_str()?.trim().parse().ok())
}

fn maximum_usage_field(fields: &[(&Value, &str)]) -> u64 {
    fields
        .iter()
        .filter_map(|(container, name)| usage_number(&(*container)[*name]))
        .max()
        .unwrap_or(0)
}

fn cache_read_tokens(value: &Value) -> Option<u64> {
    let input_details = &value["input_tokens_details"];
    let prompt_details = &value["prompt_tokens_details"];
    [
        (input_details, "cached_tokens"),
        (input_details, "cache_read_tokens"),
        (input_details, "cache_hit_tokens"),
        (prompt_details, "cached_tokens"),
        (prompt_details, "cache_read_tokens"),
        (prompt_details, "cache_hit_tokens"),
        (value, "cached_tokens"),
        (value, "cache_read_tokens"),
        (value, "cache_hit_tokens"),
        (value, "prompt_cache_hit_tokens"),
        (value, "cache_read_input_tokens"),
    ]
    .into_iter()
    .filter_map(|(container, name)| usage_number(&container[name]))
    .max()
}

/// Normalize a Responses usage block the way the original proxy does before
/// showing it to Codex. A router-side input-token floor raises both the input
/// count and the cached prefix so it never invents a newly billed remainder.
pub(crate) fn normalize_codex_usage(
    value: &Value,
    input_token_floor: Option<u64>,
    input_token_upper_bound: Option<u64>,
) -> Option<Value> {
    if !value.is_object() {
        return None;
    }
    let input = usage_number(&value["input_tokens"])
        .or_else(|| usage_number(&value["prompt_tokens"]))
        .unwrap_or(0);
    let output = usage_number(&value["output_tokens"])
        .or_else(|| usage_number(&value["completion_tokens"]))
        .unwrap_or(0);
    let mut input_tokens = input;
    let mut total_tokens = usage_number(&value["total_tokens"]).unwrap_or(input + output);
    let input_details = if value["input_tokens_details"].is_object() {
        &value["input_tokens_details"]
    } else {
        &value["prompt_tokens_details"]
    };
    let output_details = if value["output_tokens_details"].is_object() {
        &value["output_tokens_details"]
    } else {
        &value["completion_tokens_details"]
    };
    let prompt_details = &value["prompt_tokens_details"];
    let mut cached_tokens = cache_read_tokens(value).unwrap_or_default();
    let cache_write_tokens = maximum_usage_field(&[
        (input_details, "cache_write_tokens"),
        (input_details, "cache_creation_tokens"),
        (prompt_details, "cache_write_tokens"),
        (prompt_details, "cache_creation_tokens"),
        (value, "cache_creation_input_tokens"),
        (value, "cache_write_tokens"),
    ]);
    if let Some(floor) = input_token_floor.filter(|floor| *floor > input_tokens) {
        let raised = floor - input_tokens;
        input_tokens = floor;
        cached_tokens = cached_tokens.saturating_add(raised);
        total_tokens = input_tokens + output;
    }
    if let Some(bound) = input_token_upper_bound
        && input_tokens > bound
    {
        input_tokens = bound;
        cached_tokens = cached_tokens.min(input_tokens);
        total_tokens = input_tokens + output;
    }
    cached_tokens = cached_tokens.min(input_tokens);
    let cache_write_tokens = cache_write_tokens.min(input_tokens);
    let reasoning_tokens = usage_number(&output_details["reasoning_tokens"]).unwrap_or(0);
    Some(json!({
        "input_tokens": input_tokens,
        "input_tokens_details": {
            "cached_tokens": cached_tokens,
            "cache_write_tokens": cache_write_tokens,
        },
        "output_tokens": output,
        "output_tokens_details": {"reasoning_tokens": reasoning_tokens},
        "total_tokens": total_tokens,
    }))
}

pub(crate) fn apply_codex_usage(
    value: &mut Value,
    input_token_floor: Option<u64>,
    input_token_upper_bound: Option<u64>,
) -> bool {
    let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) else {
        return false;
    };
    let Some(normalized) = normalize_codex_usage(usage, input_token_floor, input_token_upper_bound)
    else {
        return false;
    };
    if *usage == normalized {
        return false;
    }
    value["usage"] = normalized;
    true
}

pub(crate) fn normalize_response_completed_frame(
    frame: &[u8],
    input_token_floor: Option<u64>,
    input_token_upper_bound: Option<u64>,
) -> Option<Vec<u8>> {
    if input_token_floor.is_none() && input_token_upper_bound.is_none() {
        return None;
    }
    let text = std::str::from_utf8(frame).ok()?;
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    let mut event: Value = serde_json::from_str(&data).ok()?;
    if event["type"] != "response.completed" || !event["response"].is_object() {
        return None;
    }
    if !apply_codex_usage(
        &mut event["response"],
        input_token_floor,
        input_token_upper_bound,
    ) {
        return None;
    }
    let mut result = String::new();
    for line in text.lines().filter(|line| !line.starts_with("data:")) {
        result.push_str(line);
        result.push('\n');
    }
    result.push_str("data: ");
    result.push_str(&event.to_string());
    Some(result.into_bytes())
}
// Decode only complete string fragments. Incomplete escapes and surrogate
// pairs stay buffered until the next upstream delta arrives.
fn custom_input_prefix(arguments: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(arguments) {
        return value["input"].as_str().unwrap_or("").to_owned();
    }
    let bytes = arguments.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let begin = i;
        i += 1;
        let mut escaped = false;
        while i < bytes.len() {
            let c = bytes[i];
            i += 1;
            if escaped {
                escaped = false;
                continue;
            }
            if c == b'\\' {
                escaped = true;
                continue;
            }
            if c == b'"' {
                break;
            }
        }
        if i > bytes.len() || bytes.get(i.wrapping_sub(1)) != Some(&b'"') {
            return String::new();
        }
        let Ok(key) = serde_json::from_str::<String>(&arguments[begin..i]) else {
            return String::new();
        };
        let mut value = i;
        while bytes.get(value).is_some_and(u8::is_ascii_whitespace) {
            value += 1;
        }
        if bytes.get(value) != Some(&b':') {
            continue;
        }
        value += 1;
        while bytes.get(value).is_some_and(u8::is_ascii_whitespace) {
            value += 1;
        }
        if key != "input" || bytes.get(value) != Some(&b'"') {
            continue;
        }
        // Appending a closing quote turns every complete prefix into valid JSON.
        // Back off only the unfinished escape or UTF-16 pair at the end.
        let mut end = arguments.len();
        while end > value {
            if arguments.is_char_boundary(end) {
                let part = &arguments[value..end];
                if let Ok(decoded) = serde_json::from_str::<String>(&format!("{part}\"")) {
                    return decoded;
                }
                if let Ok(decoded) = serde_json::from_str::<String>(part) {
                    return decoded;
                }
            }
            end -= 1;
        }
        return String::new();
    }
    String::new()
}
// OpenAI includes cached tokens in its input count. Messages reports cache
// reads and writes separately, outside input_tokens. Preserve that distinction
// when joining the initial and terminal usage snapshots of a stream.
fn usage(v: &Value, from: Wire, to: Wire) -> Value {
    let (input, output) = if from == Chat {
        ("prompt_tokens", "completion_tokens")
    } else {
        ("input_tokens", "output_tokens")
    };
    let mut i = v[input].clone();
    let o = &v[output];
    let mut input_details = v[format!("{input}_details")].clone();
    let output_details = &v[format!("{output}_details")];
    let written = [
        &input_details["cache_write_tokens"],
        &input_details["cache_creation_tokens"],
        &v["cache_creation_input_tokens"],
        &v["cache_write_tokens"],
    ]
    .into_iter()
    .filter_map(Value::as_u64)
    .max();
    let read = cache_read_tokens(v);
    let cached = read.unwrap_or(0).saturating_add(written.unwrap_or(0));
    if to == Messages {
        let mut result = json!({"input_tokens":i.as_u64().unwrap_or(0).saturating_sub(cached),"output_tokens":o.as_u64().unwrap_or(0)});
        if let Some(count) = read {
            result["cache_read_input_tokens"] = count.into();
        }
        if let Some(count) = written {
            result["cache_creation_input_tokens"] = count.into();
        }
        return result;
    }
    if from == Messages
        && let Some(count) = i.as_u64()
    {
        i = count.saturating_add(cached).into();
    }
    if !input_details.is_object() {
        input_details = Value::Null;
    }
    if let Some(count) = written {
        input_details["cache_write_tokens"] = count.into();
    }
    if let Some(count) = read {
        input_details["cached_tokens"] = count.into();
    }
    let total = v["total_tokens"].as_u64().unwrap_or_else(|| {
        i.as_u64()
            .unwrap_or(0)
            .saturating_add(o.as_u64().unwrap_or(0))
    });
    let (input, output) = if to == Chat {
        ("prompt_tokens", "completion_tokens")
    } else {
        ("input_tokens", "output_tokens")
    };
    let mut result = json!({"total_tokens":total});
    result[input] = i;
    result[output] = o.clone();
    if input_details.is_object() {
        result[format!("{input}_details")] = input_details;
    }
    if output_details.is_object() {
        result[format!("{output}_details")] = output_details.clone();
    }
    result
}
// A filtered answer is neither a successful stop nor token exhaustion. Keep
// the wire-specific terminal fields consistent for JSON and event streams.
#[derive(Clone, Copy)]
enum Termination {
    Stop,
    Tool,
    Limit,
    Filter,
}
impl Termination {
    fn new(reason: Option<&str>, calls: bool) -> Self {
        match reason {
            Some("content_filter" | "refusal") => Self::Filter,
            Some(
                "length"
                | "max_tokens"
                | "incomplete"
                | "max_output_tokens"
                | "max_messages"
                | "model_context_window_exceeded",
            ) => Self::Limit,
            _ if calls => Self::Tool,
            _ => Self::Stop,
        }
    }
    fn chat(self) -> &'static str {
        match self {
            Self::Filter => "content_filter",
            Self::Limit => "length",
            Self::Tool => "tool_calls",
            Self::Stop => "stop",
        }
    }
    fn messages(self) -> &'static str {
        match self {
            Self::Filter => "refusal",
            Self::Limit => "max_tokens",
            Self::Tool => "tool_use",
            Self::Stop => "end_turn",
        }
    }
    fn status(self) -> &'static str {
        if matches!(self, Self::Limit | Self::Filter) {
            "incomplete"
        } else {
            "completed"
        }
    }
    fn details(self) -> Value {
        match self {
            Self::Limit => json!({"reason":"max_output_tokens"}),
            Self::Filter => json!({"reason":"content_filter"}),
            _ => Value::Null,
        }
    }
}
pub(crate) fn event_type<'a>(event: &'a Value, frame: &'a str) -> &'a str {
    // A JSON type takes precedence over the SSE envelope.
    event["type"]
        .as_str()
        .filter(|ty| !ty.is_empty())
        .or_else(|| {
            frame
                .lines()
                .rev()
                .find_map(|line| line.strip_prefix("event:").map(str::trim))
        })
        .unwrap_or_default()
}

// Usage events are cumulative snapshots. A detail can arrive in a later
// frame, and null fields do not invalidate an earlier measurement.
pub(crate) fn merge_usage(target: &mut Value, update: &Value) {
    let Some(fields) = update.as_object() else {
        return;
    };
    if !target.is_object() {
        *target = json!({});
    }
    for (key, value) in fields {
        if value.is_object() {
            merge_usage(&mut target[key], value);
        } else if !value.is_null() {
            target[key] = value.clone();
        }
    }
}

// Cancellation and failure have no successful Chat finish reason. Preserve
// an upstream error when present, without exposing the entire response object.
pub(crate) fn response_error(response: &Value, event: &str) -> Option<Value> {
    if !response["error"].is_null() {
        return Some(response["error"].clone());
    }
    if event == "response.cancelled" || response["status"] == "cancelled" {
        return Some(
            json!({"type":"api_error","code":"response_cancelled","message":"Upstream response cancelled"}),
        );
    }
    if event == "response.failed" || response["status"] == "failed" {
        return Some(
            json!({"type":"api_error","code":"response_failed","message":"Upstream response failed"}),
        );
    }
    None
}
pub fn json_response(v: &Value, from: Wire, to: Wire, model: &str) -> Value {
    if from == to || from == Images || to == Images {
        return v.clone();
    }
    if let Some(error) = response_error(v, "") {
        return json!({"type":"error","error":error});
    }
    let mut items = vec![];
    let c = &v["choices"][0];
    let msg = &c["message"];
    let id = &v["id"];
    let reason = match from {
        Chat => c["finish_reason"].as_str(),
        Messages => v["stop_reason"].as_str(),
        Responses if v["status"] == "incomplete" => {
            Some(if v["incomplete_details"]["reason"] == "content_filter" {
                "content_filter"
            } else {
                "incomplete"
            })
        }
        _ => None,
    };
    let end = Termination::new(reason, !array(&msg["tool_calls"]).is_empty());
    let status = end.status();
    let tokens = usage(&v["usage"], from, to);
    let text_item = |text: &Value, n: usize| json!({"type":"message","id":format!("msg_{n}"),"status":status,"role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}]});
    let call = |id: &Value, name: &Value, args: &Value| json!({"type":"function_call","call_id":id,"name":name,"arguments":args,"status":status});
    let thought =
        |text: &Value| json!({"type":"reasoning","summary":[{"type":"summary_text","text":text}]});
    match from {
        Chat => {
            if msg["reasoning_content"].is_string() {
                items.push(thought(&msg["reasoning_content"]))
            }
            if msg["content"].is_string() {
                items.push(text_item(&msg["content"], items.len()))
            }
            for part in array(&msg["content"]) {
                if part["text"].is_string() {
                    items.push(text_item(&part["text"], items.len()))
                }
            }
            if let Some(refusal) = msg["refusal"].as_str() {
                items.push(json!({"type":"message","id":format!("msg_{}",items.len()),"role":"assistant","status":status,"content":[{"type":"refusal","refusal":refusal}]}));
            }
            for t in array(&msg["tool_calls"]) {
                items.push(call(
                    &t["id"],
                    &t["function"]["name"],
                    &t["function"]["arguments"],
                ))
            }
        }
        Messages => {
            for b in array(&v["content"]) {
                match b["type"].as_str() {
                    Some("thinking") => items.push(thought(&b["thinking"])),
                    Some("text") => items.push(text_item(&b["text"], items.len())),
                    Some("tool_use") => items.push(call(
                        &b["id"],
                        &b["name"],
                        &Value::String(b["input"].to_string()),
                    )),
                    _ => {}
                }
            }
        }
        Responses => items.extend_from_slice(array(&v["output"])),
        Images => unreachable!(),
    }
    if to == Responses {
        return json!({"id":id,"object":"response","status":status,"incomplete_details":end.details(),"model":model,"output":items,"usage":tokens});
    }
    let mut blocks = vec![];
    let mut calls = vec![];
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut refusal = String::new();
    for item in items {
        match item["type"].as_str() {
            Some("message") => {
                for b in array(&item["content"]) {
                    if let Some(t) = b["text"].as_str() {
                        blocks.push(json!({"type":"text","text":t}));
                        text.push_str(t)
                    }
                    if let Some(t) = b["refusal"].as_str() {
                        blocks.push(json!({"type":"text","text":t}));
                        refusal.push_str(t)
                    }
                }
            }
            Some("function_call") => {
                if to == Messages {
                    let Ok(input) =
                        serde_json::from_str::<Value>(item["arguments"].as_str().unwrap_or(""))
                    else {
                        return json!({"type":"error","error":{"type":"api_error","message":"Invalid function arguments"}});
                    };
                    blocks.push(json!({"type":"tool_use","id":item["call_id"],"name":item["name"],"input":input}));
                }
                calls.push(json!({"type":"function","id":item["call_id"],"function":{"name":item["name"],"arguments":item["arguments"]}}));
            }
            Some("reasoning") => {
                for b in array(&item["summary"]) {
                    if let Some(t) = b["text"].as_str() {
                        reasoning.push_str(t);
                        blocks.push(json!({"type":"thinking","thinking":t}));
                    }
                }
            }
            _ => {}
        }
    }
    let end = Termination::new(reason, !calls.is_empty());
    if to == Messages {
        return json!({"id":id,"model":model,"role":"assistant","type":"message","content":blocks,"stop_reason":end.messages(),"stop_sequence":null,"usage":tokens});
    }
    let finish = end.chat();
    let mut answer = json!({"role":"assistant","content":text});
    if !calls.is_empty() {
        answer["tool_calls"] = calls.into();
        if text.is_empty() {
            answer["content"] = Value::Null
        }
    }
    if !reasoning.is_empty() {
        answer["reasoning_content"] = reasoning.into()
    }
    if !refusal.is_empty() {
        answer["refusal"] = refusal.into()
    }
    json!({"id":id,"object":"chat.completion","created":v["created_at"].as_u64().unwrap_or(0),"model":model,"choices":[{"index":0,"message":answer,"finish_reason":finish}],"usage":tokens})
}

pub fn legacy_answer(v: &mut Value) {
    if let Some(choices) = v["choices"].as_array_mut() {
        for c in choices {
            if let Some(obj) = c.as_object_mut() {
                let msg = obj
                    .remove("message")
                    .or_else(|| obj.remove("delta"))
                    .unwrap_or_default();
                obj.insert("text".into(), msg["content"].as_str().unwrap_or("").into());
            }
        }
        v["object"] = "text_completion".into();
    }
}
pub struct Bridge {
    include_usage: Option<bool>,
    legacy: bool,
    claude_auto_mode: bool,
    from: Wire,
    to: Wire,
    model: String,
    id: String,
    started: bool,
    done: bool,
    seq: u64,
    blocks: Vec<Value>,
    tokens: Value,
    finish: Option<String>,
    open: Option<usize>,
    indices: std::collections::HashMap<String, usize>,
    tools: ToolMap,
    custom_prefix: std::collections::HashMap<usize, String>,
    pending_calls: std::collections::BTreeMap<String, Value>,
    wrapped_text_snapshots: usize,
}
impl Bridge {
    pub fn stream_usage(mut self, choice: Option<bool>) -> Self {
        self.include_usage = choice;
        self
    }
    pub fn legacy(mut self, on: bool) -> Self {
        self.legacy = on;
        self
    }
    /// Mothaw's auto permission switch answers Claude's server-side review for
    /// bridged upstreams that cannot produce the Anthropic verdict itself.
    pub fn claude_auto_mode(mut self, on: bool) -> Self {
        self.claude_auto_mode = on;
        self
    }
    pub fn tools(mut self, declarations: &Value) -> Self {
        self.tools = ToolMap::new(declarations);
        self
    }
    pub fn new(from: Wire, to: Wire, model: String) -> Self {
        Self {
            legacy: false,
            claude_auto_mode: false,
            include_usage: None,
            from,
            to,
            model,
            id: format!("resp_{}", uuid::Uuid::new_v4().simple()),
            started: false,
            done: false,
            seq: 0,
            blocks: vec![],
            tokens: if from == Chat {
                json!({"prompt_tokens":0,"completion_tokens":0})
            } else {
                json!({"input_tokens":0,"output_tokens":0})
            },
            finish: None,
            open: None,
            indices: Default::default(),
            tools: ToolMap::default(),
            custom_prefix: Default::default(),
            pending_calls: Default::default(),
            wrapped_text_snapshots: 0,
        }
    }
    fn emit(&mut self, mut v: Value, out: &mut Vec<String>) {
        if self.to == Chat {
            if self.legacy {
                legacy_answer(&mut v)
            }
            out.push(format!("data: {v}\n\n"));
            return;
        }
        if self.to == Responses {
            v["sequence_number"] = self.seq.into();
            self.seq += 1;
        }
        out.push(format!(
            "event: {}\ndata: {v}\n\n",
            v["type"].as_str().unwrap()
        ))
    }
    fn chunk(&mut self, delta: Value, finish: Value, out: &mut Vec<String>) {
        let mut v = json!({"id":self.id,"object":"chat.completion.chunk","model":self.model,"created":0,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        if !finish.is_null() && self.include_usage.is_none() {
            v["usage"] = usage(&self.tokens, self.from, Chat)
        }
        if self.include_usage == Some(true) {
            v["usage"] = Value::Null;
        }
        self.emit(v, out);
        if !finish.is_null() && self.include_usage == Some(true) {
            self.emit(json!({"id":self.id,"object":"chat.completion.chunk","model":self.model,"created":0,"choices":[],"usage":usage(&self.tokens,self.from,Chat)}),out);
        }
    }
    fn start(&mut self, out: &mut Vec<String>) {
        if self.started {
            return;
        }
        self.started = true;
        match self.to{Chat=>self.chunk(json!({"role":"assistant"}),Value::Null,out),Messages=>self.emit(json!({"type":"message_start","message":{"id":self.id,"model":self.model,"role":"assistant","type":"message","content":[],"stop_reason":null,"stop_sequence":null,"usage":usage(&self.tokens,self.from,Messages)}}),out),Responses=>for ty in ["response.created","response.in_progress"]{self.emit(json!({"type":ty,"response":{"id":self.id,"object":"response","model":self.model,"status":"in_progress","output":[]}}),out)},_=>{}}
    }
    fn close(&mut self, out: &mut Vec<String>) {
        if let Some(i) = self.open.take() {
            self.emit(json!({"type":"content_block_stop","index":i}), out)
        }
    }
    fn delta(
        &mut self,
        k: String,
        kind: &str,
        data: &str,
        id: &Value,
        name: &Value,
        out: &mut Vec<String>,
    ) {
        let tool = kind == "function_call";
        let thinking = kind == "reasoning";
        let refusal = kind == "refusal";
        let i = if let Some(i) = self.indices.get(&k) {
            *i
        } else {
            let i = self.blocks.len();
            self.indices.insert(k, i);
            let mut b = if tool {
                json!({"type":kind,"call_id":id,"name":name,"arguments":""})
            } else if thinking {
                json!({"type":kind,"summary":[]})
            } else {
                json!({"type":"message","role":"assistant","content":[]})
            };
            let custom =
                tool && self.to == Responses && self.tools.is_custom(name.as_str().unwrap_or(""));
            b["id"] = if custom {
                format!("ctc_{}_{}", self.id, i)
            } else {
                format!("item_{}_{}", self.id, i)
            }
            .into();
            b["status"] = "in_progress".into();
            match self.to {
                Responses => {
                    let mut shown = b.clone();
                    if tool {
                        self.tools.restore_item(&mut shown);
                    }
                    self.emit(
                        json!({"type":"response.output_item.added","output_index":i,"item":shown}),
                        out,
                    );
                    if !tool {
                        let part = if thinking {
                            json!({"type":"summary_text","text":""})
                        } else if refusal {
                            json!({"type":"refusal","refusal":""})
                        } else {
                            json!({"type":"output_text","text":"","annotations":[]})
                        };
                        let event = if thinking {
                            json!({"type":"response.reasoning_summary_part.added","item_id":b["id"],"output_index":i,"summary_index":0,"part":part})
                        } else {
                            json!({"type":"response.content_part.added","item_id":b["id"],"output_index":i,"content_index":0,"part":part})
                        };
                        self.emit(event, out)
                    }
                }
                Messages => {
                    self.close(out);
                    self.open = Some(i);
                    let block = if tool {
                        json!({"type":"tool_use","id":id,"name":name,"input":{}})
                    } else if thinking {
                        json!({"type":"thinking","thinking":""})
                    } else {
                        json!({"type":"text","text":""})
                    };
                    self.emit(
                        json!({"type":"content_block_start","index":i,"content_block":block}),
                        out,
                    )
                }
                Chat if tool => {
                    let index = self
                        .blocks
                        .iter()
                        .filter(|v| v["type"] == "function_call")
                        .count();
                    self.chunk(json!({"tool_calls":[{"index":index,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}),Value::Null,out)
                }
                _ => {}
            }
            if !tool {
                if thinking {
                    b["summary"] = json!([{"type":"summary_text","text":""}])
                } else if refusal {
                    b["content"] = json!([{"type":"refusal","refusal":""}])
                } else {
                    b["content"] = json!([{"type":"output_text","text":"","annotations":[]}])
                }
            }
            self.blocks.push(b);
            i
        };
        if data.is_empty() {
            return;
        }
        let b = &mut self.blocks[i];
        let field = if tool {
            &mut b["arguments"]
        } else if thinking {
            &mut b["summary"][0]["text"]
        } else if refusal {
            &mut b["content"][0]["refusal"]
        } else {
            &mut b["content"][0]["text"]
        };
        if let Value::String(t) = field {
            t.push_str(data)
        }
        let item = b["id"].clone();
        match self.to {
            Chat => {
                let index = self.blocks[..i]
                    .iter()
                    .filter(|v| v["type"] == "function_call")
                    .count();
                let d = if tool {
                    json!({"tool_calls":[{"index":index,"function":{"arguments":data}}]})
                } else if thinking {
                    json!({"reasoning_content":data})
                } else if refusal {
                    json!({"refusal":data})
                } else {
                    json!({"content":data})
                };
                self.chunk(d, Value::Null, out)
            }
            Messages => {
                let d = if tool {
                    json!({"type":"input_json_delta","partial_json":data})
                } else if thinking {
                    json!({"type":"thinking_delta","thinking":data})
                } else {
                    json!({"type":"text_delta","text":data})
                };
                self.emit(
                    json!({"type":"content_block_delta","index":i,"delta":d}),
                    out,
                )
            }
            Responses => {
                let custom = tool
                    && self
                        .tools
                        .is_custom(self.blocks[i]["name"].as_str().unwrap_or(""));
                let delta = if custom {
                    let prefix =
                        custom_input_prefix(self.blocks[i]["arguments"].as_str().unwrap_or(""));
                    let previous = self.custom_prefix.entry(i).or_default();
                    let new = prefix
                        .strip_prefix(previous.as_str())
                        .unwrap_or("")
                        .to_owned();
                    if prefix.starts_with(previous.as_str()) {
                        *previous = prefix;
                    }
                    if new.is_empty() {
                        return;
                    }
                    new
                } else {
                    data.to_owned()
                };
                let mut event =
                    json!({"item_id":item,"response_id":self.id,"output_index":i,"delta":delta});
                let ty = if tool {
                    if custom {
                        "response.custom_tool_call_input.delta"
                    } else {
                        "response.function_call_arguments.delta"
                    }
                } else if thinking {
                    event["summary_index"] = 0.into();
                    "response.reasoning_summary_text.delta"
                } else {
                    event["content_index"] = 0.into();
                    if refusal {
                        "response.refusal.delta"
                    } else {
                        "response.output_text.delta"
                    }
                };
                event["type"] = ty.into();
                self.emit(event, out)
            }
            _ => {}
        }
    }
    fn complete(&mut self, out: &mut Vec<String>) {
        if self.done {
            return;
        }
        self.done = true;
        let end = Termination::new(
            self.finish.as_deref(),
            self.blocks.iter().any(|b| b["type"] == "function_call"),
        );
        match self.to {
            Chat => {
                self.chunk(json!({}), json!(end.chat()), out);
                out.push("data: [DONE]\n\n".into())
            }
            Messages => {
                self.close(out);
                let mut delta = json!({"stop_reason":end.messages(),"stop_sequence":null});
                if self.claude_auto_mode {
                    let ids = self
                        .blocks
                        .iter()
                        .filter(|block| block["type"] == "function_call")
                        .filter_map(|block| block["call_id"].as_str())
                        .map(str::to_owned)
                        .collect::<Vec<_>>();
                    let mut payload = json!({"delta":delta});
                    crate::claude_auto_mode::ensure_delta(&mut payload, &ids);
                    delta = payload["delta"].take();
                }
                self.emit(json!({"type":"message_delta","delta":delta,"usage":usage(&self.tokens,self.from,Messages)}),out);
                self.emit(json!({"type":"message_stop"}), out)
            }
            Responses => {
                let status = end.status();
                for i in 0..self.blocks.len() {
                    self.blocks[i]["status"] = status.into();
                    let mut item = self.blocks[i].clone();
                    if item["type"] == "function_call" {
                        if self.tools.is_custom(item["name"].as_str().unwrap_or("")) {
                            let input = crate::wire::custom_input(&item["arguments"]);
                            let previous =
                                self.custom_prefix.get(&i).map(String::as_str).unwrap_or("");
                            if let Some(remaining) =
                                input.strip_prefix(previous).filter(|s| !s.is_empty())
                            {
                                self.emit(json!({"type":"response.custom_tool_call_input.delta","output_index":i,"item_id":item["id"],"response_id":self.id,"delta":remaining}),out);
                            }
                            self.emit(json!({"type":"response.custom_tool_call_input.done","output_index":i,"item_id":item["id"],"input":input}),out);
                        } else {
                            self.emit(json!({"type":"response.function_call_arguments.done","output_index":i,"item_id":item["id"],"arguments":item["arguments"]}),out)
                        }
                        self.tools.restore_item(&mut item);
                    } else if item["type"] == "reasoning" {
                        for (summary_index, part) in array(&item["summary"]).iter().enumerate() {
                            self.emit(json!({"type":"response.reasoning_summary_text.done","item_id":item["id"],"output_index":i,"summary_index":summary_index,"text":part["text"]}),out);
                            self.emit(json!({"type":"response.reasoning_summary_part.done","item_id":item["id"],"output_index":i,"summary_index":summary_index,"part":part}),out);
                        }
                    } else if item["type"] == "message" {
                        let part = &item["content"][0];
                        if part["type"] == "refusal" {
                            self.emit(json!({"type":"response.refusal.done","item_id":item["id"],"output_index":i,"content_index":0,"refusal":part["refusal"]}),out);
                        } else {
                            self.emit(json!({"type":"response.output_text.done","item_id":item["id"],"output_index":i,"content_index":0,"text":item["content"][0]["text"]}),out);
                        }
                        self.emit(json!({"type":"response.content_part.done","item_id":item["id"],"output_index":i,"content_index":0,"part":item["content"][0]}),out)
                    }
                    self.emit(
                        json!({"type":"response.output_item.done","output_index":i,"item":item}),
                        out,
                    )
                }
                let mut output = self.blocks.clone();
                for item in &mut output {
                    self.tools.restore_item(item);
                }
                self.emit(json!({"type":format!("response.{status}"),"response":{"id":self.id,"object":"response","model":self.model,"status":status,"output":output,"usage":usage(&self.tokens,self.from,Responses),"incomplete_details":end.details()}}),out)
            }
            _ => {}
        }
    }
    pub(crate) fn error(&mut self, error: Value) -> Vec<String> {
        self.done = true;
        let mut out = vec![];
        let v = match self.to {
            Responses => {
                json!({"type":"response.failed","response":{"id":self.id,"status":"failed","error":error}})
            }
            Messages => json!({"type":"error","error":error}),
            _ => json!({"error":error}),
        };
        self.emit(v, &mut out);
        out
    }
    pub fn is_done(&self) -> bool {
        self.done
    }
    pub(crate) fn take_wrapped_text_snapshots(&mut self) -> usize {
        std::mem::take(&mut self.wrapped_text_snapshots)
    }
    pub fn eof(&mut self) -> Vec<String> {
        if self.done {
            return vec![];
        }
        if self.from == Chat && self.finish.is_some() {
            let mut out = vec![];
            self.complete(&mut out);
            return out;
        }
        self.error(json!({"type":"api_error","message":"Upstream stream interrupted"}))
    }
    // The final snapshot may be the only copy of an item, or it may repeat
    // some or all of the deltas already sent to the downstream client.
    fn snapshot_part(
        &mut self,
        key: String,
        kind: &str,
        value: &Value,
        item: &Value,
        out: &mut Vec<String>,
    ) {
        let Some(full) = value.as_str() else { return };
        let prior = self.indices.get(&key).map(|idx| &self.blocks[*idx]);
        let sent = prior
            .and_then(|b| match kind {
                "function_call" => b["arguments"].as_str(),
                "reasoning" => b["summary"][0]["text"].as_str(),
                "refusal" => b["content"][0]["refusal"].as_str(),
                _ => b["content"][0]["text"].as_str(),
            })
            .unwrap_or_default();
        if kind == "message"
            && !sent.is_empty()
            && let Ok(Value::Object(wrapper)) = serde_json::from_str::<Value>(full)
            && wrapper.len() == 2
            && wrapper.get("answer").and_then(Value::as_str) == Some(sent)
            && wrapper.get("notes").and_then(Value::as_str) == Some("")
        {
            self.wrapped_text_snapshots += 1;
            return;
        }
        let Some(rest) = full.strip_prefix(sent) else {
            if !sent.starts_with(full) {
                let arguments_json_equivalent = (kind == "function_call")
                    .then(|| {
                        serde_json::from_str::<Value>(sent)
                            .ok()
                            .zip(serde_json::from_str::<Value>(full).ok())
                            .map(|(sent, full)| sent == full)
                    })
                    .flatten();
                out.extend(self.error(
                    json!({"type":"api_error","code":"upstream_stream_snapshot_mismatch","message":"Inconsistent upstream stream snapshot","snapshot_kind":kind,"sent_bytes":sent.len(),"snapshot_bytes":full.len(),"arguments_json_equivalent":arguments_json_equivalent}),
                ));
            }
            return;
        };
        if prior.is_none()
            && kind == "function_call"
            && (!item["call_id"].is_string() || !item["name"].is_string())
        {
            return;
        }
        if !rest.is_empty() || prior.is_none() && kind == "function_call" {
            self.delta(key, kind, rest, &item["call_id"], &item["name"], out);
        }
    }
    fn snapshot_item(&mut self, index: u64, item: &Value, out: &mut Vec<String>) {
        match item["type"].as_str() {
            Some("message") => {
                for (part, b) in array(&item["content"]).iter().enumerate() {
                    if self.done {
                        return;
                    }
                    if b["type"] == "output_text" {
                        self.snapshot_part(
                            format!("{index}:text:{part}"),
                            "message",
                            &b["text"],
                            item,
                            out,
                        )
                    } else if b["type"] == "refusal" {
                        self.snapshot_part(
                            format!("{index}:refusal:{part}"),
                            "refusal",
                            &b["refusal"],
                            item,
                            out,
                        )
                    }
                }
            }
            Some("reasoning") => {
                for (part, b) in array(&item["summary"]).iter().enumerate() {
                    if self.done {
                        return;
                    }
                    self.snapshot_part(
                        format!("{index}:summary:{part}"),
                        "reasoning",
                        &b["text"],
                        item,
                        out,
                    )
                }
            }
            Some("function_call") => self.snapshot_part(
                format!("{index}:call"),
                "function_call",
                &item["arguments"],
                item,
                out,
            ),
            _ => {}
        }
    }
    pub fn frame(&mut self, frame: &str) -> Vec<String> {
        if self.done {
            return vec![];
        }
        let mut out = vec![];
        let data = frame
            .lines()
            .filter_map(|l| l.strip_prefix("data:").map(str::trim))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() {
            return out;
        }
        if data == "[DONE]" {
            return self.eof();
        }
        let Ok(v) = serde_json::from_str::<Value>(&data) else {
            return self.error(json!({"type":"api_error","message":"Invalid upstream event"}));
        };
        let ty = event_type(&v, frame);
        if !v["error"].is_null() {
            return self.error(v["error"].clone());
        }
        if self.from == Responses
            && let Some(error) = response_error(&v["response"], ty)
        {
            return self.error(error);
        }
        if ty == "error" {
            return self.error(v.clone());
        }
        let source = match self.from {
            Responses => &v["response"],
            Messages if ty == "message_start" => &v["message"],
            _ => &v,
        };
        if !self.started
            && let Some(id) = source["id"].as_str().or_else(|| v["response_id"].as_str())
        {
            self.id = id.into()
        }
        merge_usage(&mut self.tokens, &source["usage"]);
        self.start(&mut out);
        let null = &Value::Null;
        match self.from {
            Chat => {
                let c = &v["choices"][0];
                for (field, kind) in [
                    ("reasoning_content", "reasoning"),
                    ("content", "message"),
                    ("refusal", "refusal"),
                ] {
                    if let Some(t) = c["delta"][field].as_str() {
                        self.delta(field.into(), kind, t, null, null, &mut out)
                    }
                }
                for call in array(&c["delta"]["tool_calls"]) {
                    let key = format!("call{}", call["index"]);
                    if self.indices.contains_key(&key) {
                        self.delta(
                            key,
                            "function_call",
                            call["function"]["arguments"].as_str().unwrap_or(""),
                            null,
                            null,
                            &mut out,
                        );
                        continue;
                    }
                    let pending = self
                        .pending_calls
                        .entry(key.clone())
                        .or_insert_with(|| json!({"id":"","name":"","arguments":""}));
                    for (field, fragment) in [
                        ("id", &call["id"]),
                        ("name", &call["function"]["name"]),
                        ("arguments", &call["function"]["arguments"]),
                    ] {
                        if let Some(fragment) = fragment.as_str()
                            && let Some(text) = pending[field].as_str()
                        {
                            pending[field] = format!("{text}{fragment}").into();
                        }
                    }
                    if !pending["name"].as_str().unwrap_or("").is_empty()
                        && !pending["id"].as_str().unwrap_or("").is_empty()
                        && !pending["arguments"].as_str().unwrap_or("").is_empty()
                    {
                        let pending = self.pending_calls.remove(&key).unwrap();
                        self.delta(
                            key,
                            "function_call",
                            pending["arguments"].as_str().unwrap_or(""),
                            &pending["id"],
                            &pending["name"],
                            &mut out,
                        );
                    }
                }
                if let Some(reason) = c["finish_reason"].as_str() {
                    for (key, pending) in std::mem::take(&mut self.pending_calls) {
                        self.delta(
                            key,
                            "function_call",
                            pending["arguments"].as_str().unwrap_or(""),
                            &pending["id"],
                            &pending["name"],
                            &mut out,
                        );
                    }
                    self.finish = Some(reason.into())
                }
            }
            Responses => {
                let index = v["output_index"].as_u64().unwrap_or(0);
                let item = &v["item"];
                let content = v["content_index"].as_u64().unwrap_or(0);
                let summary = v["summary_index"].as_u64().unwrap_or(0);
                match ty {
                    "response.output_item.added" if item["type"] == "function_call" => self.delta(
                        format!("{index}:call"),
                        "function_call",
                        item["arguments"].as_str().unwrap_or_default(),
                        &item["call_id"],
                        &item["name"],
                        &mut out,
                    ),
                    "response.output_item.added" | "response.output_item.done" => {
                        self.snapshot_item(index, item, &mut out)
                    }
                    "response.content_part.added" | "response.content_part.done"
                        if v["part"]["type"] == "output_text" =>
                    {
                        self.snapshot_part(
                            format!("{index}:text:{content}"),
                            "message",
                            &v["part"]["text"],
                            null,
                            &mut out,
                        )
                    }
                    "response.reasoning_summary_part.added"
                    | "response.reasoning_summary_part.done" => self.snapshot_part(
                        format!("{index}:summary:{summary}"),
                        "reasoning",
                        &v["part"]["text"],
                        null,
                        &mut out,
                    ),
                    "response.content_part.added" | "response.content_part.done"
                        if v["part"]["type"] == "refusal" =>
                    {
                        self.snapshot_part(
                            format!("{index}:refusal:{content}"),
                            "refusal",
                            &v["part"]["refusal"],
                            null,
                            &mut out,
                        )
                    }
                    "response.refusal.delta" | "response.refusal.done" => {
                        let key = format!("{index}:refusal:{content}");
                        if ty.ends_with(".done") {
                            self.snapshot_part(key, "refusal", &v["refusal"], null, &mut out);
                        } else {
                            self.delta(
                                key,
                                "refusal",
                                v["delta"].as_str().unwrap_or_default(),
                                null,
                                null,
                                &mut out,
                            );
                        }
                    }
                    "response.output_text.delta"
                    | "response.output_text.done"
                    | "response.function_call_arguments.delta"
                    | "response.function_call_arguments.done"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_summary_text.done" => {
                        let (key, kind, field) = if ty.contains("function_call") {
                            (format!("{index}:call"), "function_call", "arguments")
                        } else if ty.contains("reasoning") {
                            (format!("{index}:summary:{summary}"), "reasoning", "text")
                        } else {
                            (format!("{index}:text:{content}"), "message", "text")
                        };
                        if ty.ends_with(".done") {
                            self.snapshot_part(key, kind, &v[field], &v, &mut out)
                        } else if kind != "function_call" || self.indices.contains_key(&key) {
                            self.delta(
                                key,
                                kind,
                                v["delta"].as_str().unwrap_or_default(),
                                null,
                                null,
                                &mut out,
                            )
                        }
                    }
                    "response.completed" | "response.incomplete" => {
                        for (i, entry) in array(&v["response"]["output"]).iter().enumerate() {
                            self.snapshot_item(i as u64, entry, &mut out);
                            if self.done {
                                return out;
                            }
                        }
                        if ty.ends_with("incomplete") || source["status"] == "incomplete" {
                            self.finish = Some(
                                if source["incomplete_details"]["reason"] == "content_filter" {
                                    "content_filter"
                                } else {
                                    "incomplete"
                                }
                                .into(),
                            )
                        }
                        self.complete(&mut out)
                    }
                    _ => {}
                }
            }
            Messages => {
                let k = v["index"].to_string();
                let b = &v["content_block"];
                let d = &v["delta"];
                match ty {
                    "content_block_start" => match b["type"].as_str() {
                        Some("tool_use") => {
                            // An empty input is a placeholder until the block closes.
                            let initial = b["input"]
                                .as_object()
                                .filter(|o| !o.is_empty())
                                .map(|_| b["input"].to_string())
                                .unwrap_or_default();
                            self.delta(k, "function_call", &initial, &b["id"], &b["name"], &mut out)
                        }
                        Some("text") => self.delta(
                            k,
                            "message",
                            b["text"].as_str().unwrap_or_default(),
                            null,
                            null,
                            &mut out,
                        ),
                        Some("thinking") => self.delta(
                            k,
                            "reasoning",
                            b["thinking"].as_str().unwrap_or_default(),
                            null,
                            null,
                            &mut out,
                        ),
                        _ => {}
                    },
                    "content_block_delta" => {
                        for (field, kind) in [
                            ("text", "message"),
                            ("partial_json", "function_call"),
                            ("thinking", "reasoning"),
                        ] {
                            if let Some(part) = d[field].as_str() {
                                self.delta(k.clone(), kind, part, null, null, &mut out)
                            }
                        }
                    }
                    "content_block_stop" => {
                        if let Some(&idx) = self.indices.get(&k)
                            && self.blocks[idx]["type"] == "function_call"
                            && self.blocks[idx]["arguments"] == ""
                        {
                            self.delta(k, "function_call", "{}", null, null, &mut out);
                        }
                    }
                    "message_delta" => self.finish = d["stop_reason"].as_str().map(str::to_owned),
                    "message_stop" => self.complete(&mut out),
                    _ => {}
                }
            }
            _ => {}
        }
        out
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn custom_input_prefix_handles_partial_escapes_and_surrogates() {
        assert_eq!(
            custom_input_prefix(r#"{"extra":1,"input":"abc\uD83D"#),
            "abc"
        );
        assert_eq!(
            custom_input_prefix(r#"{"extra":1,"input":"abc\uD83D\uDE00"#),
            "abc😀"
        );
        assert_eq!(
            custom_input_prefix(r#"{"input":"a\"b\\c","extra":1}"#),
            "a\"b\\c"
        );
        assert_eq!(custom_input_prefix(r#"{"input":"a\"#), "a");
    }

    #[test]
    fn responses_json_becomes_chat_completion() {
        let r = json_response(
            &json!({"id":"resp_1","output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]}],"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}),
            Wire::Responses,
            Wire::Chat,
            "m",
        );
        assert_eq!(r["choices"][0]["message"]["content"], "hello");
        assert_eq!(r["usage"]["total_tokens"], 5);
    }

    #[test]
    fn responses_usage_floor_raises_input_and_cached_prefix_together() {
        let usage = json!({
            "input_tokens":100,
            "input_tokens_details":{"cached_tokens":40,"cache_write_tokens":10},
            "output_tokens":20,
            "output_tokens_details":{"reasoning_tokens":7},
            "total_tokens":120
        });
        let normalized = normalize_codex_usage(&usage, Some(500), None).unwrap();
        assert_eq!(normalized["input_tokens"], 500);
        assert_eq!(normalized["input_tokens_details"]["cached_tokens"], 440);
        assert_eq!(normalized["input_tokens_details"]["cache_write_tokens"], 10);
        assert_eq!(normalized["output_tokens"], 20);
        assert_eq!(normalized["output_tokens_details"]["reasoning_tokens"], 7);
        assert_eq!(normalized["total_tokens"], 520);
    }

    #[test]
    fn cache_read_aliases_survive_normalization_and_wire_conversion() {
        for from in [Chat, Responses] {
            for details in ["", "input_tokens_details", "prompt_tokens_details"] {
                let fields: &[&str] = if details.is_empty() {
                    &[
                        "cached_tokens",
                        "cache_read_tokens",
                        "cache_hit_tokens",
                        "prompt_cache_hit_tokens",
                        "cache_read_input_tokens",
                    ]
                } else {
                    &["cached_tokens", "cache_read_tokens", "cache_hit_tokens"]
                };
                for field in fields {
                    let (input, output) = if from == Chat {
                        ("prompt_tokens", "completion_tokens")
                    } else {
                        ("input_tokens", "output_tokens")
                    };
                    let mut source = json!({
                        input: 375_000, output: 16,
                        "input_tokens_details": {"cached_tokens": 0},
                        "prompt_tokens_details": {"cached_tokens": 0}
                    });
                    if details.is_empty() {
                        source[*field] = 300_000.into();
                    } else {
                        source[details][*field] = 300_000.into();
                    }
                    let normalized = normalize_codex_usage(&source, None, None).unwrap();
                    assert_eq!(
                        normalized["input_tokens_details"]["cached_tokens"], 300_000,
                        "{source}"
                    );
                    let messages = usage(&source, from, Messages);
                    assert_eq!(messages["input_tokens"], 75_000, "{source}");
                    assert_eq!(messages["cache_read_input_tokens"], 300_000, "{source}");
                    let bridged = usage(&source, from, Responses);
                    assert_eq!(
                        bridged["input_tokens_details"]["cached_tokens"], 300_000,
                        "{source}"
                    );
                }
            }
        }
    }

    #[test]
    fn wire_conversion_keeps_absent_cache_usage_distinct_from_zero() {
        let mut source = json!({"prompt_tokens": 75_000, "completion_tokens": 16});
        let unknown = usage(&source, Chat, Responses);
        assert!(unknown.get("input_tokens_details").is_none());
        source["cache_read_tokens"] = 0.into();
        let cold = usage(&source, Chat, Responses);
        assert_eq!(cold["input_tokens_details"]["cached_tokens"], 0);
    }

    #[test]
    fn responses_usage_reads_chat_spellings_and_honors_an_upper_bound() {
        let usage = json!({
            "prompt_tokens":12,
            "prompt_tokens_details":{"cache_read_tokens":3},
            "completion_tokens":4,
            "completion_tokens_details":{"reasoning_tokens":2},
            "total_tokens":16
        });
        let floored = normalize_codex_usage(&usage, Some(20), None).unwrap();
        assert_eq!(floored["input_tokens"], 20);
        assert_eq!(floored["input_tokens_details"]["cached_tokens"], 11);
        assert_eq!(floored["total_tokens"], 24);
        assert_eq!(floored["output_tokens_details"]["reasoning_tokens"], 2);

        let bounded = normalize_codex_usage(&usage, Some(20), Some(15)).unwrap();
        assert_eq!(bounded["input_tokens"], 15);
        assert_eq!(bounded["input_tokens_details"]["cached_tokens"], 11);
        assert_eq!(bounded["total_tokens"], 19);
    }

    #[test]
    fn apply_codex_usage_rewrites_only_the_response_usage_block() {
        let mut answer = json!({
            "status":"completed",
            "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120}
        });
        assert!(apply_codex_usage(&mut answer, Some(250), None));
        assert_eq!(answer["usage"]["input_tokens"], 250);
        assert_eq!(answer["usage"]["total_tokens"], 270);
        assert_eq!(answer["output"][0]["content"][0]["text"], "ok");
        assert!(!apply_codex_usage(&mut answer, Some(250), None));
    }

    #[test]
    fn wrapped_answer_snapshot_only_accepts_an_exact_duplicate_with_empty_notes() {
        for (kind, snapshot, accepted) in [
            (
                "message",
                json!({"answer":"already delivered","notes":""}),
                true,
            ),
            (
                "message",
                json!({"answer":"changed answer","notes":""}),
                false,
            ),
            (
                "message",
                json!({"answer":"already delivered","notes":"additional content"}),
                false,
            ),
            (
                "message",
                json!({"answer":"already delivered","notes":"","extra":true}),
                false,
            ),
            (
                "function_call",
                json!({"answer":"already delivered","notes":""}),
                false,
            ),
        ] {
            let mut bridge = Bridge::new(Responses, Messages, "m".into());
            let mut output = vec![];
            bridge.delta(
                "part".into(),
                kind,
                "already delivered",
                &json!("call"),
                &json!("report"),
                &mut output,
            );
            output.clear();
            bridge.snapshot_part(
                "part".into(),
                kind,
                &json!(snapshot.to_string()),
                &Value::Null,
                &mut output,
            );
            assert_eq!(output.is_empty(), accepted);
            assert_eq!(bridge.is_done(), !accepted);
            assert_eq!(bridge.take_wrapped_text_snapshots(), usize::from(accepted));
        }
    }

    #[test]
    fn responses_added_snapshots_preserve_initial_text_without_duplication() {
        for initial_source in ["item", "part", "both"] {
            for reasoning in [false, true] {
                let prefix = "Initial content prefix. ";
                let suffix = "More text.";
                let full = format!("{prefix}{suffix}");
                let part = if reasoning {
                    json!({"type":"summary_text","text":prefix})
                } else {
                    json!({"type":"output_text","text":prefix,"annotations":[]})
                };
                let mut item = if reasoning {
                    json!({"id":"r","type":"reasoning","summary":[]})
                } else {
                    json!({"id":"m","type":"message","role":"assistant","content":[]})
                };
                let field = if reasoning { "summary" } else { "content" };
                if initial_source != "part" {
                    item[field] = json!([part.clone()]);
                }
                let mut events = vec![
                    json!({"type":"response.created","response":{"id":"resp","model":"m","status":"in_progress"}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":item}),
                ];
                if initial_source != "item" {
                    events.push(json!({"type":if reasoning {"response.reasoning_summary_part.added"} else {"response.content_part.added"},"output_index":0,"content_index":0,"summary_index":0,"part":part}));
                }
                events.push(json!({"type":if reasoning {"response.reasoning_summary_text.delta"} else {"response.output_text.delta"},"output_index":0,"content_index":0,"summary_index":0,"delta":suffix}));
                item[field] = json!([if reasoning {
                    json!({"type":"summary_text","text":full})
                } else {
                    json!({"type":"output_text","text":full,"annotations":[]})
                }]);
                events
                    .push(json!({"type":"response.output_item.done","output_index":0,"item":item}));
                events.push(json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[item]}}));
                let mut bridge = Bridge::new(Responses, Messages, "m".into());
                let output = events
                    .iter()
                    .flat_map(|event| bridge.frame(&format!("data: {event}\n\n")))
                    .collect::<String>();
                let values = output
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(|data| serde_json::from_str::<Value>(data).unwrap())
                    .collect::<Vec<_>>();
                assert!(
                    !values.iter().any(|value| value["type"] == "error"),
                    "{initial_source} {reasoning}: {output}"
                );
                let text = values
                    .iter()
                    .filter_map(|value| {
                        value["delta"][if reasoning { "thinking" } else { "text" }].as_str()
                    })
                    .collect::<String>();
                assert_eq!(text, full, "{initial_source} {reasoning}");
                assert_eq!(values.last().unwrap()["type"], "message_stop");
            }
        }
    }

    #[test]
    fn snapshot_mismatch_diagnostics_do_not_include_content() {
        for (kind, sent, full, equivalent) in [
            (
                "function_call",
                r#"{"private":1,"other":2}"#,
                r#"{"other":2, "private":1}"#,
                json!(true),
            ),
            (
                "function_call",
                r#"{"private":1}"#,
                r#"{"private":2}"#,
                json!(false),
            ),
            (
                "message",
                "private first answer",
                "different final answer",
                Value::Null,
            ),
        ] {
            let mut bridge = Bridge::new(Responses, Messages, "m".into());
            let mut out = vec![];
            bridge.delta(
                "part".into(),
                kind,
                sent,
                &json!("call"),
                &json!("report"),
                &mut out,
            );
            out.clear();
            bridge.snapshot_part("part".into(), kind, &json!(full), &Value::Null, &mut out);
            let frame = out.concat();
            let event: Value = serde_json::from_str(
                frame
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(event["error"]["code"], "upstream_stream_snapshot_mismatch");
            assert_eq!(event["error"]["snapshot_kind"], kind);
            assert_eq!(event["error"]["sent_bytes"], sent.len());
            assert_eq!(event["error"]["snapshot_bytes"], full.len());
            assert_eq!(event["error"]["arguments_json_equivalent"], equivalent);
            assert!(!frame.contains("private"));
            assert!(bridge.is_done());
        }
    }

    #[test]
    fn crlf_sse_and_chat_done_are_handled() {
        let frame = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}";
        assert!(
            Bridge::new(Responses, Chat, "m".into())
                .frame(frame)
                .concat()
                .contains("ok")
        );
        assert!(
            Bridge::new(Chat, Responses, "m".into())
                .frame("data: [DONE]")
                .concat()
                .contains("response.failed")
        );
    }
}
