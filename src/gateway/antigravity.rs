//! Antigravity's direct and native-catalog bridge streaming contracts.

use axum::http::HeaderMap;
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

const TOOL_MEDIA_HEADER: &str = "x-young-router-antigravity-tool-media";
const PLAN_GUIDANCE: &str = "Your current update_steps checklist still has unfinished work. Continue the user's request with a real tool call. For requested files, write and verify them before marking them done; chat text is not a saved file. Do not repeat completed writes. If blocked, report the failure in update_steps or ask for missing input. Close the checklist before the final answer.";
static TEXT_CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^\s*(?:```|~~~)tool_call[ \t]*\r?\n\s*\{\s*"name"\s*:\s*"[\w.:-]+"\s*,\s*"arguments"\s*:"#,
    )
    .unwrap()
});
static TEXT_RELAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:\[Tool Result name="[\w.:-]+" call_id="[\w.:-]*"\]:|<(?:gp_)?tool_call>[ \t]*\{\s*"(?:id|name|arguments)"\s*:)"#,
    )
    .unwrap()
});
static TEXT_ACT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^<act>[ \t]*(?:\r?\n[ \t]*)?\{\s*"(?:arguments|name)"\s*:"#).unwrap()
});
static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(`{3,}|~{3,})([^\r\n]*)").unwrap());

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let value = headers.get(name)?.to_str().ok()?;
    (!value.trim().is_empty()).then_some(value)
}

/// Whether the local Antigravity native-catalog bridge forwarded this request.
pub(super) fn is_forwarded_bridge_request(headers: &HeaderMap) -> bool {
    header_text(headers, "x-young-router-client")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("antigravity"))
}

/// Whether this is either supported Antigravity path: the marked native bridge
/// or the Enterprise Gateway, which calls the OpenAI wire directly and names
/// itself in its user agent.
pub(super) fn is_antigravity_client(headers: &HeaderMap) -> bool {
    if is_forwarded_bridge_request(headers) {
        return true;
    }
    let Some(user_agent) = header_text(headers, "user-agent") else {
        return false;
    };
    let Some(prefix) = user_agent.get(..12) else {
        return false;
    };
    prefix.eq_ignore_ascii_case("antigravity/")
        && user_agent
            .as_bytes()
            .get(12)
            .is_some_and(u8::is_ascii_digit)
}

fn tool_media_positions(headers: &HeaderMap) -> HashSet<String> {
    header_text(headers, TOOL_MEDIA_HEADER)
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::to_owned)
        .collect()
}

/// Identify a native follow-up whose last input came from a tool.
pub(super) fn is_bridge_tool_followup(headers: &HeaderMap, body: &Value) -> bool {
    let Some(messages) = body["messages"].as_array() else {
        return false;
    };
    let Some(mut index) = messages.len().checked_sub(1) else {
        return false;
    };
    if !is_antigravity_client(headers) {
        return false;
    }
    let mut last = &messages[index];
    if last["role"] == "user" {
        if !is_forwarded_bridge_request(headers)
            || index == 0
            || !tool_media_positions(headers).contains(&index.to_string())
        {
            return false;
        }
        index -= 1;
        last = &messages[index];
    }
    last.is_object() && last["role"] == "tool" && truthy(&last["tool_call_id"])
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn user_turn_indices(headers: &HeaderMap, messages: &[Value]) -> Option<HashSet<usize>> {
    if !is_antigravity_client(headers) {
        return None;
    }
    let bridge = is_forwarded_bridge_request(headers);
    let users: HashSet<_> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] == "user")
        .map(|(index, _)| index)
        .collect();
    let after_tool: HashSet<_> = users
        .iter()
        .copied()
        .filter(|index| *index > 0 && messages[index - 1]["role"] == "tool")
        .collect();
    if !bridge {
        return Some(users.difference(&after_tool).copied().collect());
    }
    let declared = tool_media_positions(headers);
    let tool_media: HashSet<_> = after_tool
        .into_iter()
        .filter(|index| declared.contains(&index.to_string()))
        .collect();
    Some(users.difference(&tool_media).copied().collect())
}

/// Continue an Antigravity checklist after a successful parallel read.
pub(super) fn continue_open_plan(headers: &HeaderMap, body: &Value) -> Option<Value> {
    if !matches!(body.get("tool_choice"), None | Some(Value::Null)) && body["tool_choice"] != "auto"
    {
        return None;
    }
    if !is_bridge_tool_followup(headers, body) {
        return None;
    }
    let tools = body["tools"].as_array()?;
    if !tools
        .iter()
        .any(|tool| tool["function"]["name"].as_str() == Some("update_steps"))
    {
        return None;
    }
    let messages = body["messages"].as_array()?;
    let users = user_turn_indices(headers, messages)?;
    let last_user = users.iter().copied().max()?;
    let mut results: HashMap<String, Value> = HashMap::new();
    for message in messages[last_user + 1..].iter().rev() {
        if message["role"] == "tool" {
            if let Some(id) = message["tool_call_id"].as_str() {
                results.insert(id.to_owned(), message["content"].clone());
            }
            continue;
        }
        if message["role"] != "assistant" {
            continue;
        }
        for call in message["tool_calls"].as_array().into_iter().flatten().rev() {
            let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            if call["function"]["name"].as_str() != Some("update_steps") {
                continue;
            }
            let raw_result = results.get(id)?.as_str()?;
            let result = if raw_result.starts_with('{') {
                serde_json::from_str::<Value>(raw_result)
                    .ok()?
                    .get("output")?
                    .as_str()?
                    .to_owned()
            } else {
                raw_result.to_owned()
            };
            let arguments = call["function"]["arguments"].as_str()?;
            let arguments = serde_json::from_str::<Value>(arguments).ok()?;
            let steps = arguments.get("steps")?.as_array()?;
            if result != "OK" {
                return None;
            }
            if !steps.iter().any(|step| {
                step.is_object()
                    && matches!(step["status"].as_str(), Some("in_progress" | "pending"))
            }) {
                return None;
            }
            let mut updated = body.clone();
            let mut next = Vec::with_capacity(messages.len() + 1);
            next.push(json!({"role":"system","content":PLAN_GUIDANCE}));
            next.extend(messages.iter().cloned());
            updated["messages"] = Value::Array(next);
            updated["tool_choice"] = json!("required");
            return Some(updated);
        }
    }
    None
}

pub(super) fn is_bridge_tool_request(headers: &HeaderMap, body: &Value) -> bool {
    if !is_antigravity_client(headers) {
        return false;
    }
    (truthy(&body["tools"]) && body["tool_choice"] != "none")
        || body["tool_choice"] == "required"
        || is_bridge_tool_followup(headers, body)
}

fn frame_payload(frame: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(frame).ok()?;
    let mut data = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("data:") {
            data.push(value.trim());
        }
    }
    if data.is_empty() {
        return None;
    }
    let data = data.join("\n");
    if data == "[DONE]" {
        return None;
    }
    serde_json::from_str(&data).ok()
}

fn choices(payload: &Value) -> Vec<Value> {
    payload["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|choice| {
            choice.is_object() && choice.get("index").and_then(Value::as_i64).unwrap_or(0) == 0
        })
        .cloned()
        .collect()
}

fn text_has_visible_content(text: &str) -> bool {
    !text.replace('\u{200b}', "").trim().is_empty()
}

fn payload_has_tool_activity(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(payload_has_tool_activity),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str).is_some_and(|kind| {
                kind.ends_with("_call")
                    || matches!(kind, "function_call" | "tool_call" | "custom_tool_call")
            }) {
                return true;
            }
            if map.get("tool_calls").is_some_and(truthy) {
                return true;
            }
            if map.get("function_call").is_some_and(truthy) {
                return true;
            }
            if map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
                && (map.contains_key("arguments") || map.contains_key("call_id"))
            {
                return true;
            }
            map.values().any(payload_has_tool_activity)
        }
        _ => false,
    }
}

/// `_stream_chunk_has_visible_output` for Chat-shaped payloads: answer text or
/// structured tool activity counts, reasoning does not.
pub(super) fn payload_has_visible_output(payload: &Value) -> bool {
    if let Some(items) = payload["choices"].as_array() {
        for choice in items {
            let delta = &choice["delta"];
            if delta["content"]
                .as_str()
                .is_some_and(text_has_visible_content)
            {
                return true;
            }
            // Legacy text completions carry the answer in the choice's own
            // ``text`` field after the bridge rewrites the Chat delta.
            if choice["text"]
                .as_str()
                .is_some_and(text_has_visible_content)
            {
                return true;
            }
        }
    }
    payload_has_tool_activity(payload)
}

pub(super) fn request_allows_empty_chat_stop(body: &Value) -> bool {
    match body.get("n") {
        None | Some(Value::Null) | Some(Value::Bool(true)) => true,
        Some(value) => value.as_f64().is_some_and(|count| count == 1.0),
    }
}

/// `_reject_empty_chat_stop` minus the raising: returns the chunk count when
/// this terminal Chat chunk is an empty stop that must not count as success.
pub(super) fn empty_chat_stop_rejection(
    chunks: &[Value],
    n_ok: bool,
    bridge_tool_request: bool,
) -> Option<usize> {
    if !n_ok {
        return None;
    }
    let last_choices = chunks.last().map(choices).unwrap_or_default();
    if !last_choices
        .iter()
        .any(|choice| matches!(choice["finish_reason"].as_str(), Some("stop" | "length")))
    {
        return None;
    }
    // The AGY bridge forwards an explicit output limit as MAX_TOKENS.
    if bridge_tool_request
        && last_choices
            .iter()
            .any(|choice| choice["finish_reason"] == "length")
    {
        return None;
    }
    for chunk in chunks {
        if payload_has_visible_output(chunk) {
            return None;
        }
        for choice in choices(chunk) {
            let delta = &choice["delta"];
            if ["refusal", "audio", "images"]
                .iter()
                .any(|key| truthy(&delta[*key]))
            {
                return None;
            }
        }
    }
    Some(chunks.len())
}

fn fence_after(fence: &str, line: &str) -> String {
    let Some(captures) = FENCE.captures(line) else {
        return fence.to_owned();
    };
    let marker = captures.get(1).unwrap().as_str();
    let info = captures.get(2).unwrap().as_str();
    if !fence.is_empty() {
        if marker.starts_with(&fence[..1]) && marker.len() >= fence.len() && info.trim().is_empty()
        {
            return String::new();
        }
    } else if !marker.starts_with('`') || !info.contains('`') {
        return marker.to_owned();
    }
    fence.to_owned()
}

fn has_relay_transcript(text: &str) -> bool {
    let lines: Vec<_> = text.split('\n').collect();
    let mut fence = String::new();
    for (index, line) in lines.iter().enumerate() {
        let probe = line.trim_start_matches(' ');
        if line.len() - probe.len() > 3 {
            continue;
        }
        let next = lines.get(index + 1).copied().unwrap_or_default();
        let act = format!("{probe}\n{next}");
        if fence.is_empty() && (TEXT_RELAY.is_match(probe) || TEXT_ACT.is_match(&act)) {
            return true;
        }
        fence = fence_after(&fence, probe);
    }
    false
}

pub(super) fn bridge_completion_error(
    chunks: &[Value],
    tools: &Value,
    required: bool,
) -> Option<String> {
    let mut text = String::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut arguments: HashMap<String, String> = HashMap::new();
    for chunk in chunks {
        for choice in choices(chunk) {
            let delta = choice
                .get("delta")
                .filter(|value| truthy(value))
                .or_else(|| choice.get("message"))
                .unwrap_or(&Value::Null);
            if let Some(content) = delta["content"].as_str() {
                text.push_str(content);
            }
            for (offset, call) in delta["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if !call.is_object() {
                    continue;
                }
                let key = call
                    .get("index")
                    .map(Value::to_string)
                    .unwrap_or_else(|| offset.to_string());
                let function = &call["function"];
                names
                    .entry(key.clone())
                    .or_default()
                    .push_str(function["name"].as_str().unwrap_or_default());
                arguments
                    .entry(key)
                    .or_default()
                    .push_str(function["arguments"].as_str().unwrap_or_default());
            }
        }
    }
    if names.is_empty() {
        if required {
            return Some(
                "Antigravity required a tool call, but the upstream model completed without one."
                    .into(),
            );
        }
        if chunks.iter().any(|chunk| {
            choices(chunk)
                .iter()
                .any(|choice| choice["finish_reason"] == "tool_calls")
        }) {
            return Some(
                "Antigravity received a tool_calls finish without a structured call.".into(),
            );
        }
        if TEXT_CALL.is_match(&text) {
            return Some(
                "Antigravity received a Markdown tool_call instead of a structured call.".into(),
            );
        }
        if super::responses_transcript::has_simulated_tool_result(&text)
            || has_relay_transcript(&text)
        {
            return Some(
                "Antigravity received a simulated tool result without a structured call.".into(),
            );
        }
        if text.trim().is_empty() {
            return Some(
                "Upstream completed without assistant text or structured tool calls".into(),
            );
        }
        return None;
    }
    let mut declared: HashSet<&str> = HashSet::new();
    for tool in tools.as_array().into_iter().flatten() {
        if tool["function"].is_object()
            && let Some(name) = tool["function"]["name"].as_str()
        {
            declared.insert(name);
        }
    }
    for (index, name) in &names {
        if name.is_empty() || !declared.contains(name.as_str()) {
            return Some(
                "Antigravity received a call outside the tools offered for this step.".into(),
            );
        }
        let raw = arguments.get(index).map(String::as_str).unwrap_or("");
        let raw = if raw.is_empty() { "{}" } else { raw };
        let Ok(args) = serde_json::from_str::<Value>(raw) else {
            return Some("Antigravity received malformed tool arguments.".into());
        };
        if !args.is_object() {
            return Some("Antigravity received non-object tool arguments.".into());
        }
    }
    None
}

/// Validate a buffered native Chat stream before exposing any frame.
pub(super) fn validate_completion_for(body: &Value, frames: &[Vec<u8>]) -> Result<(), String> {
    let chunks: Vec<_> = frames
        .iter()
        .filter_map(|frame| frame_payload(frame))
        .collect();
    let required = body["tool_choice"] == "required";
    let terminal = chunks.iter().any(|chunk| {
        choices(chunk).iter().any(|choice| {
            matches!(
                choice["finish_reason"].as_str(),
                Some("stop" | "tool_calls")
            )
        })
    });
    if !terminal {
        return Ok(());
    }
    bridge_completion_error(&chunks, &body["tools"], required).map_or(Ok(()), Err)
}

/// Validate one streamed Antigravity response at its terminal frame.
///
/// Deltas are forwarded as they arrive; only the terminal frame is withheld
/// until the complete sample can be checked for an undeclared or malformed
/// call. A failure therefore becomes an in-stream error after the already
/// delivered output instead of replaying the turn on another route.
pub(super) struct StreamValidation {
    tools: Value,
    required: bool,
    chunks: Vec<Value>,
    terminal: bool,
    n_ok: bool,
    empty_stop: Option<usize>,
}

impl StreamValidation {
    pub fn new(body: &Value) -> Self {
        Self {
            tools: body["tools"].clone(),
            required: body["tool_choice"] == "required",
            chunks: Vec::new(),
            terminal: false,
            n_ok: request_allows_empty_chat_stop(body),
            empty_stop: None,
        }
    }

    /// Observe one client-facing Chat SSE frame.
    ///
    /// Returns `Some(Err(_))` when a terminal answer is invalid. The terminal
    /// frame itself must not be forwarded in that case.
    pub fn observe(&mut self, frame: &[u8]) -> Option<Result<(), String>> {
        if self.terminal {
            return None;
        }
        let payload = frame_payload(frame)?;
        if !payload["error"].is_null()
            || matches!(payload["type"].as_str(), Some("error" | "response.failed"))
        {
            // A transport or upstream error already terminates the stream;
            // do not append a second "missing finish_reason" error.
            self.terminal = true;
            return None;
        }
        let terminal = choices(&payload).iter().any(|choice| {
            choice["finish_reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())
        });
        self.chunks.push(payload);
        if !terminal {
            return None;
        }
        self.terminal = true;
        let decisions = self.chunks.iter().flat_map(choices).collect::<Vec<_>>();
        if !decisions.iter().any(|choice| {
            matches!(
                choice["finish_reason"].as_str(),
                Some("stop" | "tool_calls")
            )
        }) {
            return Some(Ok(()));
        }
        if let Some(message) = bridge_completion_error(&self.chunks, &self.tools, self.required) {
            return Some(Err(message));
        }
        if self.n_ok
            && let Some(count) = empty_chat_stop_rejection(&self.chunks, self.n_ok, true)
        {
            self.empty_stop = Some(count);
        }
        Some(Ok(()))
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// Consume the empty-chat-stop verdict recorded by `observe`.
    pub fn take_empty_chat_stop(&mut self) -> Option<usize> {
        self.empty_stop.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(rows: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in rows {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        headers
    }

    fn request() -> Value {
        json!({
            "model":"test-neon",
            "stream":true,
            "messages":[
                {"role":"user","content":"Save the fixture result."},
                {"role":"assistant","tool_calls":[{"id":"read_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"read_1","content":"fixture result"}
            ],
            "tools":[{"type":"function","function":{"name":"save"}}]
        })
    }

    fn frame(delta: Value, reason: Option<&str>) -> Vec<u8> {
        format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]})
        )
        .into_bytes()
    }

    #[test]
    fn identifies_both_antigravity_paths_and_declared_tool_media() {
        let bridge = headers(&[("x-young-router-client", "antigravity")]);
        let direct = headers(&[("user-agent", "Antigravity/2.43.0")]);
        assert!(is_forwarded_bridge_request(&bridge));
        assert!(!is_forwarded_bridge_request(&direct));
        assert!(is_antigravity_client(&direct));
        assert!(!is_antigravity_client(&headers(&[(
            "user-agent",
            "OtherClient"
        )])));

        let body = request();
        assert!(is_bridge_tool_followup(&bridge, &body));
        let mut media = body.clone();
        media["messages"].as_array_mut().unwrap().push(json!({
            "role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]
        }));
        assert!(!is_bridge_tool_followup(&bridge, &media));
        let mut with_position = bridge.clone();
        with_position.insert(TOOL_MEDIA_HEADER, "3".parse().unwrap());
        assert!(is_bridge_tool_followup(&with_position, &media));
        assert!(is_bridge_tool_followup(&direct, &body));
        let mut next = body.clone();
        next["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"Next request"}));
        assert!(!is_bridge_tool_followup(&direct, &next));
    }

    #[test]
    fn bridge_tool_requests_require_an_antigravity_client() {
        let body = request();
        assert!(is_bridge_tool_request(
            &headers(&[("x-young-router-client", "antigravity")]),
            &body
        ));
        assert!(is_bridge_tool_request(
            &headers(&[("user-agent", "antigravity/2.43.0")]),
            &body
        ));
        assert!(!is_bridge_tool_request(
            &headers(&[("user-agent", "OtherClient")]),
            &body
        ));
        let mut required = request();
        required.as_object_mut().unwrap().remove("tools");
        required["tool_choice"] = "required".into();
        assert!(is_bridge_tool_request(
            &headers(&[("user-agent", "antigravity/2.43.0")]),
            &required
        ));
        assert!(!is_bridge_tool_request(
            &headers(&[("user-agent", "OtherClient")]),
            &required
        ));
    }

    #[test]
    fn completion_validation_matches_bridge_tool_contract() {
        let body = request();
        let save = frame(
            json!({"tool_calls":[{"index":0,"id":"real","function":{"name":"save","arguments":"{\"text\":\"draft\"}"}}]}),
            None,
        );
        let end = frame(json!({}), Some("tool_calls"));
        assert_eq!(validate_completion_for(&body, &[save, end]), Ok(()));
        let stop = frame(json!({"content":"# Draft"}), Some("stop"));
        let mut required = body.clone();
        required["tool_choice"] = "required".into();
        assert!(validate_completion_for(&required, &[stop]).is_err());
        let receipt = frame(
            json!({"content":"[Tool result for save]: simulated"}),
            Some("stop"),
        );
        assert!(validate_completion_for(&body, &[receipt]).is_err());
        let fenced = frame(
            json!({"content":"~~~text\n[Tool result for save]: simulated\n~~~"}),
            Some("stop"),
        );
        assert_eq!(validate_completion_for(&body, &[fenced]), Ok(()));
    }

    #[test]
    fn simulated_receipts_respect_markdown_boundaries_and_envelopes() {
        let label = "[Tool result for save]: simulated";
        for text in [
            format!("~~~text\n{label}\n~~~"),
            format!("> {label}"),
            format!("    {label}"),
            "Saved and checked.".into(),
            r#"<tool_call>{"example": true}</tool_call>"#.into(),
        ] {
            let chunks = [json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}]})];
            assert_eq!(
                bridge_completion_error(&chunks, &json!([]), false),
                None,
                "{text}"
            );
        }
        let buffered = [
            json!({"choices":[{"message":{"content":format!("{label}\n[Assistant]: Saved.")},"finish_reason":"stop"}]}),
        ];
        assert!(
            bridge_completion_error(&buffered, &json!([]), false)
                .unwrap()
                .contains("simulated tool result")
        );
        for envelope in [
            r#"<tool_call>{"id":"fake","name":"save","arguments":{}}</gp_tool_call>"#,
            "<act>\n{\"arguments\":{\"CommandLine\":\"echo sample\\n\" bad quote\"}}\n</act>",
            r#"[Tool Result name="save" call_id=""]: claimed"#,
        ] {
            let chunks =
                [json!({"choices":[{"message":{"content":envelope},"finish_reason":"stop"}]})];
            assert!(
                bridge_completion_error(&chunks, &json!([]), false)
                    .unwrap()
                    .contains("simulated tool result"),
                "{envelope}"
            );
            let fenced = [
                json!({"choices":[{"message":{"content":format!("~~~text\n{envelope}\n~~~")},"finish_reason":"stop"}]}),
            ];
            assert_eq!(
                bridge_completion_error(&fenced, &json!([]), false),
                None,
                "{envelope}"
            );
        }
    }

    #[test]
    fn tool_calls_assemble_fragments_and_validate_object_arguments() {
        let tools = json!([{"type":"function","function":{"name":"save"}}]);
        let fragment = |name: &str, args: &str| json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":name,"arguments":args}}]}}]});
        let end = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
        for required in [false, true] {
            let chunks = [
                fragment("sa", "{\"text\":\""),
                fragment("ve", "draft\"}"),
                end.clone(),
            ];
            assert_eq!(bridge_completion_error(&chunks, &tools, required), None);
            for args in ["{\"text\":", "null", "[]"] {
                let chunks = [fragment("save", args), end.clone()];
                assert!(
                    bridge_completion_error(&chunks, &tools, required)
                        .unwrap()
                        .contains("tool arguments")
                );
            }
            assert_eq!(
                bridge_completion_error(&[fragment("save", "{}"), end.clone()], &tools, required),
                None
            );
            assert_eq!(
                bridge_completion_error(
                    &[fragment("save", "{\"other\":\"value\"}"), end.clone()],
                    &tools,
                    required
                ),
                None
            );
        }
    }

    #[test]
    fn incremental_validation_waits_for_and_checks_the_terminal_frame() {
        let body = request();
        let fragment = frame(
            json!({"tool_calls":[{"index":0,"id":"real","function":{"name":"save","arguments":"{\"text\":"}}]}),
            None,
        );
        let complete = frame(
            json!({"tool_calls":[{"index":0,"function":{"arguments":"\"draft\"}"}}]}),
            None,
        );
        let terminal = frame(json!({}), Some("tool_calls"));
        let mut validation = StreamValidation::new(&body);
        assert_eq!(validation.observe(&fragment), None);
        assert!(!validation.is_terminal());
        assert_eq!(validation.observe(&complete), None);
        assert_eq!(validation.observe(&terminal), Some(Ok(())));
        assert!(validation.is_terminal());

        let mut invalid = StreamValidation::new(&body);
        assert_eq!(invalid.observe(&fragment), None);
        assert_eq!(
            invalid.observe(&frame(json!({}), Some("tool_calls"))),
            Some(Err("Antigravity received malformed tool arguments.".into()))
        );

        let mut limited = StreamValidation::new(&body);
        assert_eq!(
            limited.observe(&frame(json!({"reasoning_content":"still thinking"}), None)),
            None
        );
        assert_eq!(
            limited.observe(&frame(json!({}), Some("length"))),
            Some(Ok(()))
        );

        let mut failed = StreamValidation::new(&body);
        assert_eq!(
            failed.observe(b"data: {\"error\":{\"message\":\"upstream\"}}\n\n"),
            None
        );
        assert!(failed.is_terminal());
    }

    #[test]
    fn open_plan_tracks_declared_tool_media_and_ignores_finished_plans() {
        let bridge = headers(&[("x-young-router-client", "antigravity")]);
        let mut body = request();
        body["messages"] = json!([
            {"role":"user","content":"Save the fixture result."},
            {"role":"assistant","tool_calls":[{"id":"plan","type":"function","function":{"name":"update_steps","arguments":"{\"steps\":[{\"status\":\"in_progress\",\"title\":\"Write\"}]}"}}]},
            {"role":"tool","tool_call_id":"plan","content":"{\"output\":\"OK\"}"}
        ]);
        body["tools"] = json!([
            {"type":"function","function":{"name":"update_steps"}},
            {"type":"function","function":{"name":"save"}}
        ]);
        assert_eq!(
            continue_open_plan(&bridge, &body).unwrap()["tool_choice"],
            "required"
        );
        let mut finished = body.clone();
        finished["messages"][1]["tool_calls"][0]["function"]["arguments"] =
            json!(r#"{"steps":[{"status":"done","title":"Write"}]}"#);
        assert!(continue_open_plan(&bridge, &finished).is_none());

        let mut media = body;
        media["messages"].as_array_mut().unwrap().push(json!({
            "role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]
        }));
        assert!(continue_open_plan(&bridge, &media).is_none());
        let mut with_position = bridge.clone();
        with_position.insert(TOOL_MEDIA_HEADER, "3".parse().unwrap());
        assert_eq!(
            continue_open_plan(&with_position, &media).unwrap()["tool_choice"],
            "required"
        );
        let mut shifted = media.clone();
        shifted["messages"].as_array_mut().unwrap().insert(
            0,
            json!({"role":"system","content":"Bridge system prompt."}),
        );
        let mut shifted_headers = bridge;
        shifted_headers.insert(TOOL_MEDIA_HEADER, "4".parse().unwrap());
        assert_eq!(
            continue_open_plan(&shifted_headers, &shifted).unwrap()["tool_choice"],
            "required"
        );
    }

    fn payload(delta: Value, reason: Option<&str>) -> Value {
        frame_payload(&frame(delta, reason)).unwrap()
    }

    #[test]
    fn visible_output_excludes_reasoning_and_whitespace() {
        assert!(payload_has_visible_output(&payload(
            json!({"content":"answer"}),
            None
        )));
        assert!(!payload_has_visible_output(&payload(
            json!({"content":"\u{200b}"}),
            None
        )));
        assert!(!payload_has_visible_output(&payload(
            json!({"reasoning_content":"thinking"}),
            None
        )));
        assert!(payload_has_visible_output(&payload(
            json!({"tool_calls":[{"index":0,"function":{"name":"save","arguments":"{}"}}]}),
            None
        )));
        assert!(!payload_has_visible_output(&payload(
            json!({}),
            Some("stop")
        )));
    }

    #[test]
    fn empty_chat_stop_rejection_matches_the_original_predicate() {
        let empty = vec![
            payload(json!({"role":"assistant"}), None),
            payload(json!({}), Some("stop")),
        ];
        assert_eq!(empty_chat_stop_rejection(&empty, true, false), Some(2));
        assert_eq!(empty_chat_stop_rejection(&empty, false, false), None);
        // The bridge forwards an explicit output limit as MAX_TOKENS.
        let limited = vec![payload(json!({}), Some("length"))];
        assert_eq!(empty_chat_stop_rejection(&limited, true, true), None);
        assert_eq!(empty_chat_stop_rejection(&limited, true, false), Some(1));
        let answer = vec![payload(json!({"content":"ok"}), Some("stop"))];
        assert_eq!(empty_chat_stop_rejection(&answer, true, false), None);
        let reasoning = vec![payload(
            json!({"reasoning_content":"thinking"}),
            Some("stop"),
        )];
        assert_eq!(empty_chat_stop_rejection(&reasoning, true, false), Some(1));
        for (field, value) in [
            ("refusal", json!("no")),
            ("audio", json!({"id":"x"})),
            ("images", json!([{"id":"x"}])),
        ] {
            let mut exempt = payload(json!({}), Some("stop"));
            exempt["choices"][0]["delta"][field] = value;
            assert_eq!(
                empty_chat_stop_rejection(&[exempt], true, false),
                None,
                "{field}"
            );
        }
        assert_eq!(
            empty_chat_stop_rejection(&[payload(json!({}), Some("tool_calls"))], true, false),
            None
        );
        assert!(!request_allows_empty_chat_stop(&json!({"n":2})));
        assert!(request_allows_empty_chat_stop(&json!({"n":1.0})));
        assert!(request_allows_empty_chat_stop(&json!({"n":true})));
        assert!(request_allows_empty_chat_stop(&json!({})));
        assert!(!request_allows_empty_chat_stop(&json!({"n":false})));
        assert!(!request_allows_empty_chat_stop(&json!({"n":"1"})));
    }

    #[test]
    fn stream_validation_surfaces_a_zero_width_empty_stop() {
        let body = request();
        let mut validation = StreamValidation::new(&body);
        assert_eq!(
            validation.observe(&frame(json!({"role":"assistant"}), None)),
            None
        );
        assert_eq!(
            validation.observe(&frame(json!({"content":"\u{200b}"}), Some("stop"))),
            Some(Ok(()))
        );
        assert_eq!(validation.take_empty_chat_stop(), Some(2));
        assert_eq!(validation.take_empty_chat_stop(), None);

        let mut visible = StreamValidation::new(&body);
        assert_eq!(
            visible.observe(&frame(json!({"content":"answer"}), Some("stop"))),
            Some(Ok(()))
        );
        assert_eq!(visible.take_empty_chat_stop(), None);

        let mut other_n = body.clone();
        other_n["n"] = json!(2);
        let mut skipped = StreamValidation::new(&other_n);
        assert_eq!(
            skipped.observe(&frame(json!({}), Some("stop"))),
            Some(Err(
                "Upstream completed without assistant text or structured tool calls".into()
            ))
        );
        assert_eq!(skipped.take_empty_chat_stop(), None);
    }
}
