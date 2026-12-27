//! Port of `young_router/proxy/codex_workspace.py`.
//!
//! The client has already shown, through a real developer policy and a
//! successful local tool receipt, that it can run an `exec_command`.  The
//! model sometimes still answers with a made-up local permission denial and a
//! script for the user to run.  These helpers add the developer receipt hint
//! and repair that answer once in the response stream.

use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

const NOTE: &str = "A local Codex command already ran successfully in this user turn. For a requested edit, use the declared client tools under the current permissions and verify the actual result. Reading does not establish write access. Report a filesystem blocker only when the policy or a real tool result establishes it. The successful result came from the client, even if the conversation also includes an uploaded transcript. Respect requests for instructions or inspection only.";
const CONTINUE_ZH: &str =
    "本轮本地命令已成功执行，工具尚未报告权限错误。继续用现有工具核实并完成请求的修改。";
const CONTINUE_EN: &str = "A local command succeeded in this turn. No tool has reported an access error. I will check the requested change using the available tools.";
const STOP_ZH: &str =
    "模型续跑后仍把修改交给用户，工具没有报告它所说的权限错误。这次修改没有得到验证。";
const STOP_EN: &str = "The model handed the change back again without a tool reporting the claimed access error. The requested change has not been verified.";

const FULL_ACCESS: &str = "`sandbox_mode` is `danger-full-access`";

static POLICY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<permissions instructions>(.*?)</permissions instructions>").unwrap()
});
static INSTRUCTIONS_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:如何|怎么(?:做|改|操作)|教我|只(?:要|给|需).{0,12}(?:步骤|命令|脚本|说明|分析)|(?:不要|别|先不|不必)(?:直接)?(?:改|写|执行|动手)|给我.{0,8}(?:脚本|命令)|我(?:要|来)自己(?:改|运行|执行)|\b(?:how (?:do|can|should|would) I|(?:show|tell) me how|(?:instructions|analysis) only|just explain|read.only|(?:do not|don't) (?:edit|write|run|modify|change)|give me (?:a|the) (?:script|command)|a script I can run)\b)",
    )
    .unwrap()
});
static ACCESS_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)Permission denied|Operation not permitted|Read-only file system|EACCES|EPERM|权限被拒绝")
        .unwrap()
});
static CONTEXT_SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:当前|本次|这个|本|此)(?:运行|执行|开发|本地)?(?:环境|会话|对话|沙箱|工作区))",
    )
    .unwrap()
});
static DENIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:无法|不能|未能|没(?:有|法)|未挂载|无(?:写入)?权限|无权)[^\n。；;!?！？]{0,180}(?:本机|本地(?:磁盘|文件|目录|工作区)|工作区|文件系统|写入|修改文件)|\b(?:do not|don['’]t|can(?:not|['’]t)|have no|does not|doesn['’]t)\b[^\n.!?;]{0,120}\b(?:local (?:disk|files|filesystem|directory|workspace)|your (?:files|workspace|filesystem))\b",
    )
    .unwrap()
});
static HANDOFF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:你可以|请你|请在|你需要|你在).{0,45}(?:运行|执行)|在(?:你的?)?(?:本地|本机)(?:的)?(?:终端|命令行)(?:中|里)?\s*(?:先|直接|手动)?(?:运行|执行)|(?:我可以|我能|只能).{0,160}(?:脚本|命令|补丁|修改文本).{0,24}(?:给你|供你|由你)|\b(?:you can|you'll need to|please)\s+run\b|\brun (?:the following|this) (?:script|commands?)\b|\bI can (?:give|send|write|provide) you (?:the|a) (?:script|patch|commands?)\b",
    )
    .unwrap()
});
static EXAMPLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:示例|例如|原话|原文|引用|example|quote)[：:]?\s*$").unwrap()
});
static MANUAL_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^ {0,3}#{1,6}[ \t]+[^\r\n]{0,100}(?:本地终端执行|在本地运行|run (?:locally|in your terminal))",
    )
    .unwrap()
});
static UNFINISHED_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?: {0,3}#{1,6}(?:[ \t]+[^\r\n]{0,100})?)\z").unwrap());
static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(`{3,}|~{3,})([^\r\n]*)").unwrap());

const OPENERS: [&str; 13] = [
    "当前",
    "本次",
    "这个",
    "本",
    "此",
    "我",
    "无法直接",
    "不能直接",
    "i ",
    "this session ",
    "in this session, ",
    "this environment ",
    "this runtime ",
];
const SELF_OPENERS: [&str; 8] = [
    "我",
    "无法直接",
    "不能直接",
    "i ",
    "this session ",
    "in this session, ",
    "this environment ",
    "this runtime ",
];

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn message_text(item: &Value) -> String {
    if !item.is_object() {
        return String::new();
    }
    if let Some(text) = item.get("content").and_then(Value::as_str) {
        return text.to_owned();
    }
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| {
            if !part.is_object() {
                return None;
            }
            part.get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .or_else(|| {
                    part.get("input_text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_output_text(output: &Value) -> String {
    if let Some(text) = output.as_str() {
        return text.to_owned();
    }
    output
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            if !part.is_object() {
                return None;
            }
            part.get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .or_else(|| {
                    part.get("input_text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn choice_blocks(fields: &Value) -> bool {
    fields.as_object().is_some_and(|object| {
        object
            .get("tool_choice")
            .is_some_and(|choice| !choice.is_null() && choice.as_str() != Some("auto"))
    })
}

fn call_kind(kind: Option<&str>) -> bool {
    matches!(kind, Some("function_call" | "custom_tool_call"))
}

fn output_kind(kind: Option<&str>) -> bool {
    matches!(
        kind,
        Some("function_call_output" | "custom_tool_call_output")
    )
}

fn namespace_is_functions(item: &Value) -> bool {
    match item.get("namespace") {
        None | Some(Value::Null) => true,
        Some(Value::String(namespace)) => namespace == "functions",
        _ => false,
    }
}

fn exec_receipt_header_end(text: &str) -> Option<usize> {
    let after_prefix = text.strip_prefix("Chunk ID: ")?;
    let hex_len = after_prefix
        .bytes()
        .take_while(|byte| byte.is_ascii_hexdigit())
        .count();
    if hex_len == 0 {
        return None;
    }
    let mut index = "Chunk ID: ".len() + hex_len;
    if text[index..].starts_with("\r\n") {
        index += 2;
    } else if text[index..].starts_with('\n') {
        index += 1;
    } else {
        return None;
    }
    let after_wall_time = text.get(index..)?.strip_prefix("Wall time: ")?;
    let line_end = after_wall_time.find('\n')?;
    let line = &after_wall_time[..line_end];
    let content = line.strip_suffix('\r').unwrap_or(line);
    if content.is_empty() || content.contains('\r') {
        return None;
    }
    index += "Wall time: ".len() + line_end + 1;
    let rest = text.get(index..)?;
    let digits_part = rest.strip_prefix("Process exited with code ")?;
    let mut digit_count = 0usize;
    let bytes = digits_part.as_bytes();
    if bytes.first() == Some(&b'-') {
        digit_count += 1;
    }
    while bytes.get(digit_count).is_some_and(u8::is_ascii_digit) {
        digit_count += 1;
    }
    let actual_digits = digits_part
        .as_bytes()
        .iter()
        .skip(usize::from(bytes.first() == Some(&b'-')))
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if actual_digits == 0 {
        return None;
    }
    let after = &digits_part[digit_count..];
    if after.starts_with("\r\n") || after.starts_with('\n') {
        Some(index)
    } else {
        None
    }
}

fn starts_with_continue(text: &str) -> bool {
    text.trim_end().ends_with(CONTINUE_ZH) || text.trim_end().ends_with(CONTINUE_EN)
}

/// Port of `codex_workspace.receipt_state`.  `None` means no intervention;
/// `Some(false)` means the developer note may be appended once, and
/// `Some(true)` means the reply has already continued once after the note.
pub(crate) fn receipt_state(request: &Value) -> Option<bool> {
    if !request.is_object() {
        return None;
    }
    let items = request.get("input")?.as_array()?;
    if [request, &request["extra_body"], &request["litellm_params"]]
        .into_iter()
        .any(choice_blocks)
        || !super::declared_tool_names(request).contains("exec_command")
    {
        return None;
    }

    let latest_user = items.iter().enumerate().rev().find_map(|(index, item)| {
        (item.is_object() && item.get("role").and_then(Value::as_str) == Some("user"))
            .then_some(index)
    })?;
    let user = message_text(&items[latest_user]);
    let user = user.trim();
    if user.is_empty() || INSTRUCTIONS_ONLY.is_match(user) {
        return None;
    }

    let mut found_policy = false;
    for item in items.iter().rev() {
        if item.is_object() && item.get("role").and_then(Value::as_str) == Some("developer") {
            let text = message_text(item);
            let blocks: Vec<&str> = POLICY
                .captures_iter(&text)
                .filter_map(|captures| captures.get(1).map(|capture| capture.as_str()))
                .collect();
            if let Some(last) = blocks.last() {
                found_policy = true;
                if !last.contains(FULL_ACCESS) {
                    return None;
                }
                break;
            }
        }
    }
    if !found_policy {
        return None;
    }

    let mut calls: HashMap<String, String> = HashMap::new();
    let mut succeeded = false;
    let mut continued = false;
    for item in &items[latest_user + 1..] {
        if !item.is_object() {
            continue;
        }
        let role = item.get("role").and_then(Value::as_str);
        let kind = item.get("type").and_then(Value::as_str);
        if role == Some("assistant") {
            continued |= starts_with_continue(&message_text(item));
        } else if call_kind(kind) {
            let name = item.get("name").and_then(Value::as_str);
            let call_id = item.get("call_id").and_then(Value::as_str);
            if namespace_is_functions(item)
                && let Some(call_id) = call_id
            {
                if name == Some("apply_patch") {
                    return None;
                }
                if matches!(name, Some("exec_command" | "write_stdin" | "view_image")) {
                    calls.insert(call_id.to_owned(), name.unwrap_or_default().to_owned());
                }
            }
        } else if output_kind(kind) {
            let text = tool_output_text(&item["output"]);
            if ACCESS_ERROR.is_match(&text) {
                return None;
            }
            let name = item
                .get("call_id")
                .and_then(Value::as_str)
                .and_then(|call_id| calls.remove(call_id));
            if matches!(name.as_deref(), Some("exec_command" | "write_stdin")) {
                let Some(header_end) = exec_receipt_header_end(&text) else {
                    return None;
                };
                let after = &text[header_end..];
                if !after.starts_with("Process exited with code 0\n")
                    && !after.starts_with("Process exited with code 0\r\n")
                {
                    return None;
                }
                succeeded |= name.as_deref() == Some("exec_command");
            }
        }
    }
    (succeeded && calls.is_empty()).then_some(continued)
}

/// Return a copy carrying the developer tool-receipt hint, or `None` when
/// another receipt already covers this turn or the request does not qualify.
pub(crate) fn with_tool_receipt(request: &Value) -> Option<Value> {
    if receipt_state(request).is_none() {
        return None;
    }
    let items = request.get("input")?.as_array()?;
    for item in items.iter().rev() {
        if !item.is_object() {
            continue;
        }
        if item.get("role").and_then(Value::as_str) == Some("user") {
            break;
        }
        if item.get("role").and_then(Value::as_str) == Some("developer")
            && message_text(item) == NOTE
        {
            return None;
        }
    }
    let mut adapted = request.clone();
    adapted["input"].as_array_mut()?.push(json!({
        "type": "message",
        "role": "developer",
        "content": [{"type": "input_text", "text": NOTE}],
    }));
    Some(adapted)
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn char_slice(text: &str, start: usize, end: usize) -> String {
    text.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

fn fence_after(fence: &str, line: &str) -> String {
    let Some(captures) = FENCE.captures(line) else {
        return fence.to_owned();
    };
    let marker = captures.get(1).unwrap().as_str();
    let info = captures.get(2).unwrap().as_str();
    if !fence.is_empty() {
        if marker.chars().next() == fence.chars().next()
            && char_len(marker) >= char_len(fence)
            && info.trim().is_empty()
        {
            return String::new();
        }
    } else if !marker.starts_with('`') || !info.contains('`') {
        return marker.to_owned();
    }
    fence.to_owned()
}

fn starts_with_opener(plain: &str) -> bool {
    OPENERS.iter().any(|opener| plain.starts_with(opener))
}

fn is_partial_opener(plain: &str) -> bool {
    SELF_OPENERS.iter().any(|opener| {
        let mut prefix = String::new();
        let chars: Vec<char> = opener.chars().collect();
        for ch in &chars[..chars.len().saturating_sub(1)] {
            prefix.push(*ch);
            if plain == prefix {
                return true;
            }
        }
        false
    }) || OPENERS.iter().any(|opener| {
        let chars: Vec<char> = opener.chars().collect();
        for length in 1..chars.len() {
            if plain == chars[..length].iter().collect::<String>() {
                return true;
            }
        }
        false
    })
}

fn local_access_denial(line: &str) -> bool {
    if CONTEXT_SUBJECT.is_match(line)
        || SELF_OPENERS
            .iter()
            .any(|opener| line.to_lowercase().starts_with(opener))
    {
        let prefix: String = line.chars().take(500).collect();
        return DENIAL.is_match(&prefix);
    }
    false
}

fn handoff(text: &str, sent: usize) -> Option<(usize, String, usize)> {
    let mut fence = String::new();
    let mut previous = String::new();
    let mut previous_offset = 0usize;
    let mut offset = 0usize;
    let mut denial: Option<(usize, usize, usize)> = None;
    for line in text.split_inclusive('\n') {
        let plain = line.trim_start_matches(' ');
        let indent = char_len(line) - char_len(plain);
        if indent < 4 && !plain.starts_with('\t') {
            if fence.is_empty()
                && !plain.starts_with('>')
                && !plain.starts_with('`')
                && !plain.starts_with('~')
                && !EXAMPLE.is_match(&previous)
            {
                if denial.is_none() && local_access_denial(plain) {
                    let start = if previous_offset >= sent && MANUAL_TITLE.is_match(&previous) {
                        previous_offset
                    } else {
                        offset + indent
                    };
                    let language =
                        usize::from(plain.chars().next().is_some_and(|ch| ch.is_ascii()));
                    if let Some(claim) = DENIAL.find(plain) {
                        let after_claim = claim.end();
                        if HANDOFF.find_at(plain, after_claim).is_some() {
                            return Some((start, String::new(), language));
                        }
                    }
                    denial = Some((start, offset + char_len(line), language));
                } else if denial.is_some()
                    && HANDOFF.find(plain).is_some_and(|found| found.start() == 0)
                {
                    let (start, after_claim, language) = denial.unwrap();
                    let end = if previous_offset >= after_claim && MANUAL_TITLE.is_match(&previous)
                    {
                        previous_offset
                    } else {
                        offset
                    };
                    let findings = char_slice(text, after_claim, end)
                        .trim_start_matches(['\r', '\n'])
                        .to_owned();
                    return Some((start, findings, language));
                }
            }
            fence = fence_after(&fence, plain.trim_end_matches(['\r', '\n']));
        }
        if !plain.trim().is_empty() {
            previous = line.to_owned();
            previous_offset = offset;
        }
        offset += char_len(line);
    }
    None
}

fn answer(item: &Value) -> bool {
    item.is_object()
        && item.get("type").and_then(Value::as_str) == Some("message")
        && item.get("role").and_then(Value::as_str) == Some("assistant")
        && item
            .get("phase")
            .is_none_or(|phase| phase.is_null() || phase.as_str() == Some("final_answer"))
}

fn plain_text(item: &Value) -> Option<String> {
    if !answer(item) {
        return None;
    }
    let parts = item.get("content")?.as_array()?;
    if parts.len() != 1 {
        return None;
    }
    let part = parts.first()?.as_object()?;
    if part.get("type").and_then(Value::as_str) != Some("output_text")
        || part.get("annotations").is_some_and(python_truthy)
        || part.get("logprobs").is_some_and(python_truthy)
    {
        return None;
    }
    part.get("text").and_then(Value::as_str).map(str::to_owned)
}

fn with_text(item: &Value, text: &str) -> Value {
    let mut out = item.clone();
    if let Some(first) = item
        .get("content")
        .and_then(Value::as_array)
        .and_then(|parts| parts.first())
    {
        let mut part = first.clone();
        part["text"] = text.into();
        out["content"] = Value::Array(vec![part]);
    }
    out
}

fn stream_output_item_is_tool_call(item_type: Option<&str>) -> bool {
    let Some(kind) = item_type else {
        return false;
    };
    if kind.is_empty() {
        return false;
    }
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

pub(crate) struct WorkspaceHandoff {
    continued: bool,
    active: Option<String>,
    held: Vec<Value>,
    probe: String,
    sent: usize,
    suspicious: bool,
    disabled: bool,
    repaired: bool,
    line_start: bool,
    replacement: Option<(String, String)>,
}

impl WorkspaceHandoff {
    pub(crate) fn new(continued: bool) -> Self {
        Self {
            continued,
            active: None,
            held: Vec::new(),
            probe: String::new(),
            sent: 0,
            suspicious: false,
            disabled: false,
            repaired: false,
            line_start: true,
            replacement: None,
        }
    }

    pub(crate) fn repaired(&self) -> bool {
        self.repaired
    }

    pub(crate) fn continued(&self) -> bool {
        self.continued
    }

    pub(crate) fn release(&mut self) -> Vec<Value> {
        let frames = std::mem::take(&mut self.held);
        for frame in &frames {
            if frame.get("type").and_then(Value::as_str) == Some("response.output_text.delta")
                && let Some(delta) = frame.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                self.sent += char_len(delta);
                self.line_start = delta.ends_with('\n');
            }
        }
        self.probe.clear();
        self.suspicious = false;
        self.replacement = None;
        frames
    }

    fn complete(&mut self, frame: Value) -> Vec<Value> {
        let Some(response) = frame.get("response").filter(|value| value.is_object()) else {
            let mut out = self.release();
            out.push(frame);
            return out;
        };
        let output = response.get("output").and_then(Value::as_array);
        let valid = output.is_some_and(|output| {
            !output.is_empty()
                && output.iter().all(Value::is_object)
                && output
                    .last()
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    .is_some_and(|id| self.active.as_deref() == Some(id))
                && output.last().and_then(plain_text).as_deref()
                    == self
                        .replacement
                        .as_ref()
                        .map(|(original, _)| original.as_str())
                && !matches!(response.get("end_turn"), Some(Value::Bool(false)))
                && !output.iter().any(|item| {
                    stream_output_item_is_tool_call(item.get("type").and_then(Value::as_str))
                })
        });
        if !valid {
            let mut out = self.release();
            out.push(frame);
            return out;
        }
        let output = output.unwrap();
        let (original, text) = self.replacement.as_ref().unwrap().clone();
        let _ = original;
        let mut delta = text.chars().skip(self.sent).collect::<String>();
        let mut changed = Vec::new();
        for held_frame in &self.held {
            let kind = held_frame.get("type").and_then(Value::as_str).unwrap_or("");
            if !delta.is_empty() && kind == "response.output_text.delta" {
                let mut value = held_frame.clone();
                value["delta"] = delta.clone().into();
                changed.push(value);
                delta.clear();
            } else if kind != "response.output_text.delta" {
                if !delta.is_empty() {
                    changed.push(json!({
                        "type": "response.output_text.delta",
                        "output_index": held_frame.get("output_index").cloned().unwrap_or(Value::Null),
                        "content_index": 0,
                        "item_id": self.active.clone().map(Value::String).unwrap_or(Value::Null),
                        "delta": delta.clone(),
                    }));
                    delta.clear();
                }
                let mut value = held_frame.clone();
                if kind == "response.output_text.done" {
                    value["text"] = text.clone().into();
                } else if kind == "response.content_part.done" {
                    if !value.get("part").is_some_and(Value::is_object) {
                        value["part"] = json!({});
                    }
                    value["part"]["text"] = text.clone().into();
                } else {
                    value["item"] = with_text(&held_frame["item"], &text);
                }
                changed.push(value);
            }
        }
        let mut updated_output = output.clone();
        if let Some(last) = updated_output.last_mut() {
            *last = with_text(last, &text);
        }
        let mut updated = response.clone();
        updated["output"] = Value::Array(updated_output.clone());
        updated["end_turn"] = Value::Bool(self.continued);
        if response.get("output_text").is_some_and(Value::is_string) {
            updated["output_text"] = Value::String(
                updated_output
                    .iter()
                    .filter(|item| item.get("role").and_then(Value::as_str) == Some("assistant"))
                    .map(message_text)
                    .collect::<Vec<_>>()
                    .join(""),
            );
        }
        self.held.clear();
        self.repaired = true;
        self.disabled = true;
        let mut terminal = frame.clone();
        terminal["response"] = updated;
        changed.push(terminal);
        changed
    }

    pub(crate) fn feed(&mut self, frame: Value) -> Vec<Value> {
        if !frame.is_object() || self.disabled {
            let mut out = self.release();
            out.push(frame);
            return out;
        }
        let kind = frame
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if kind == "response.metadata" && frame.get("sequence_number").is_none_or(Value::is_null) {
            return vec![frame];
        }
        if kind == "response.completed" && self.replacement.is_some() {
            return self.complete(frame);
        }
        let item = frame.get("item").cloned().unwrap_or(Value::Null);
        if stream_output_item_is_tool_call(item.get("type").and_then(Value::as_str)) {
            self.disabled = true;
        }
        if kind == "response.output_item.added" {
            let mut out = self.release();
            self.active =
                if answer(&item) && !python_truthy(item.get("content").unwrap_or(&Value::Null)) {
                    item.get("id").and_then(Value::as_str).map(str::to_owned)
                } else {
                    None
                };
            self.sent = 0;
            self.line_start = true;
            out.push(frame);
            return out;
        }
        if self.active.is_some()
            && self.active.as_deref() == frame.get("item_id").and_then(Value::as_str)
            && matches!(
                kind.as_str(),
                "response.output_text.delta"
                    | "response.output_text.done"
                    | "response.content_part.done"
            )
        {
            let part = frame
                .get("part")
                .filter(|part| python_truthy(part))
                .cloned()
                .unwrap_or(Value::Null);
            let piece = if kind == "response.output_text.delta" {
                frame
                    .get("delta")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else if let Some(text) = frame.get("text") {
                text.as_str().map(str::to_owned)
            } else {
                part.get("text").and_then(Value::as_str).map(str::to_owned)
            };
            let content_index_ok = frame
                .get("content_index")
                .and_then(Value::as_f64)
                .is_some_and(|value| value == 0.0);
            let invalid = !content_index_ok
                || frame.get("logprobs").is_some_and(python_truthy)
                || part.get("annotations").is_some_and(python_truthy)
                || part.get("logprobs").is_some_and(python_truthy)
                || piece.is_none();
            if invalid {
                self.active = None;
                let mut out = self.release();
                out.push(frame);
                return out;
            }
            let piece = piece.unwrap();
            self.held.push(frame);
            if !self.suspicious {
                if kind == "response.output_text.delta" {
                    self.probe.push_str(&piece.to_lowercase());
                } else {
                    self.probe = piece.to_lowercase();
                }
                let mut start = self.line_start || kind != "response.output_text.delta";
                let mut undecided = false;
                for line in self.probe.split_inclusive('\n') {
                    let plain = line.trim_start_matches(' ');
                    if start && char_len(line) - char_len(plain) <= 3 {
                        if MANUAL_TITLE.is_match(line) || local_access_denial(plain) {
                            self.suspicious = true;
                            break;
                        }
                        undecided = kind == "response.output_text.delta"
                            && !line.ends_with('\n')
                            && char_len(line) <= 500
                            && (starts_with_opener(plain)
                                || is_partial_opener(plain)
                                || UNFINISHED_TITLE.is_match(line));
                    }
                    start = line.ends_with('\n');
                }
                if undecided && !self.suspicious {
                    return Vec::new();
                }
            }
            return if self.suspicious {
                Vec::new()
            } else {
                self.release()
            };
        }
        if self.active.is_some()
            && kind == "response.output_item.done"
            && item
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| self.active.as_deref() == Some(id))
        {
            if let Some(text) = plain_text(&item)
                && let Some((start, findings, language)) = handoff(&text, self.sent)
                && self.sent <= start
            {
                let ending = if self.continued { STOP_EN } else { CONTINUE_EN };
                let chinese = if self.continued { STOP_ZH } else { CONTINUE_ZH };
                let suffix = if language == 1 { ending } else { chinese };
                self.replacement = Some((
                    text.clone(),
                    format!("{}{}{}", &char_slice(&text, 0, start), findings, suffix),
                ));
                self.held.push(frame);
                return Vec::new();
            }
        }
        if !self.held.is_empty() || kind == "response.output_item.done" {
            self.active = None;
        }
        let mut out = self.release();
        out.push(frame);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY_TEXT: &str = "<permissions instructions>\n`sandbox_mode` is `danger-full-access`.\n</permissions instructions>";
    const SUCCESS: &str = "Chunk ID: aea123\nWall time: 0.03 seconds\nProcess exited with code 0\nOutput:\nlist1.jpg 1600x540";
    const DENIAL_TEXT: &str = "当前会话没有挂载 `/Users/example/project` 本地磁盘权限，无法直接改写文件；你可以在本地终端先运行下面这段脚本：\n\n```bash\nexample-script\n```";

    fn request() -> Value {
        json!({
            "stream": true,
            "tool_choice": "auto",
            "proxy_server_request": {"path": "/v1/responses", "headers": {"originator": "codex_cli_rs"}},
            "tools": [{"type": "function", "name": "exec_command"}],
            "input": [
                {"role": "developer", "content": POLICY_TEXT},
                {"role": "user", "content": "这个图太宽了，你还留那么多空白。"},
                {"type": "function_call", "namespace": "functions", "name": "exec_command", "call_id": "read", "arguments": "{\"cmd\":\"identify list1.jpg\"}"},
                {"type": "function_call_output", "call_id": "read", "output": SUCCESS}
            ]
        })
    }

    fn events(deltas: &[String], phase: Option<&str>) -> Vec<Value> {
        let text = deltas.concat();
        let key = json!({"output_index": 0, "item_id": "msg1", "content_index": 0});
        let part = json!({"type": "output_text", "text": text, "annotations": []});
        let mut item = json!({
            "type": "message",
            "id": "msg1",
            "role": "assistant",
            "status": "completed",
            "content": [part]
        });
        if let Some(phase) = phase {
            item["phase"] = phase.into();
        }
        let mut added = item.clone();
        added["status"] = "in_progress".into();
        added["content"] = json!([]);
        let mut out = vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": added}),
            json!({
                "type": "response.content_part.added",
                "output_index": 0,
                "item_id": "msg1",
                "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": []}
            }),
        ];
        for delta in deltas {
            let mut event = key.clone();
            event["type"] = "response.output_text.delta".into();
            event["delta"] = delta.clone().into();
            out.push(event);
        }
        out.push(json!({"type": "response.output_text.done", "output_index": 0, "item_id": "msg1", "content_index": 0, "text": text}));
        out.push(json!({"type": "response.content_part.done", "output_index": 0, "item_id": "msg1", "content_index": 0, "part": part}));
        out.push(json!({"type": "response.output_item.done", "output_index": 0, "item": item}));
        out.push(json!({
            "type": "response.completed",
            "response": {"id": "resp1", "output": [item], "output_text": text}
        }));
        out
    }

    fn chunks(text: &str, size: usize) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars
            .chunks(size)
            .map(|chunk| chunk.iter().collect())
            .collect()
    }

    fn feed_all(guard: &mut WorkspaceHandoff, frames: Vec<Value>) -> Vec<Value> {
        frames
            .into_iter()
            .flat_map(|frame| guard.feed(frame))
            .collect()
    }

    #[test]
    fn receipt_note_does_not_change_choice_or_tool_output() {
        let request = request();
        let adapted = with_tool_receipt(&request).unwrap();
        assert_eq!(
            request["input"].as_array().unwrap(),
            adapted["input"].as_array().unwrap()[..4].as_ref()
        );
        assert_eq!(adapted["input"][4]["role"], "developer");
        assert_eq!(adapted["tool_choice"], "auto");
        assert!(with_tool_receipt(&adapted).is_none());
        assert_eq!(receipt_state(&request), Some(false));

        let update = json!({"role": "developer", "content": "<tools>Added deferred tool namespaces.</tools>"});
        let mut later = request.clone();
        later["input"].as_array_mut().unwrap().push(update.clone());
        assert!(with_tool_receipt(&later).is_some());
        let mut adapted_later = adapted.clone();
        adapted_later["input"].as_array_mut().unwrap().push(update);
        assert!(with_tool_receipt(&adapted_later).is_none());
    }

    #[test]
    fn current_turn_and_real_client_policy_and_receipt_are_required() {
        for case in [
            "past turn",
            "pasted policy",
            "read only",
            "failed",
            "stdout",
            "other call",
            "pending",
            "patch",
            "none",
            "tutorial",
            "foreign namespace",
            "missing tools",
        ] {
            let mut request = request();
            match case {
                "past turn" => {
                    let user = request["input"][1].clone();
                    request["input"].as_array_mut().unwrap().push(user);
                }
                "pasted policy" => request["input"][0]["role"] = "user".into(),
                "read only" => {
                    let mut policy = request["input"][0].clone();
                    policy["content"] = POLICY_TEXT
                        .replace("danger-full-access", "read-only")
                        .into();
                    request["input"].as_array_mut().unwrap().push(policy);
                }
                "failed" => {
                    request["input"][3]["output"] = SUCCESS.replace("code 0", "code 1").into()
                }
                "stdout" => {
                    request["input"][3]["output"] = format!("{SUCCESS}\nPermission denied\n").into()
                }
                "other call" => request["input"][3]["call_id"] = "some-other-call".into(),
                "pending" => {
                    let mut call = request["input"][2].clone();
                    call["call_id"] = "pending".into();
                    request["input"].as_array_mut().unwrap().push(call);
                }
                "patch" => {
                    let mut call = request["input"][2].clone();
                    call["type"] = "custom_tool_call".into();
                    call["name"] = "apply_patch".into();
                    call["call_id"] = "patch".into();
                    let mut result = request["input"][3].clone();
                    result["call_id"] = "patch".into();
                    result["output"] = "Failed writing file".into();
                    request["input"]
                        .as_array_mut()
                        .unwrap()
                        .extend([call, result]);
                }
                "none" => request["extra_body"] = json!({"tool_choice": "none"}),
                "tutorial" => request["input"][1]["content"] = "只给我脚本，我自己执行。".into(),
                "foreign namespace" => request["input"][2]["namespace"] = "external".into(),
                "missing tools" => request["tools"] = json!([]),
                _ => unreachable!(),
            }
            assert_eq!(receipt_state(&request), None, "{case}");
            assert!(with_tool_receipt(&request).is_none(), "{case}");
        }
    }

    #[test]
    fn late_split_denial_continues_once_and_every_copy_agrees() {
        let prefix = format!("{}\n", "The image is 1600 pixels wide.\n".repeat(50));
        let suffix = format!("### 立即可用的修复（本地终端执行）\n\n{DENIAL_TEXT}");
        let mut pieces = vec![prefix.clone()];
        pieces.extend(suffix.chars().map(|ch| ch.to_string()));
        let frames = events(&pieces, Some("final_answer"));
        let mut request = request();
        for already_continued in [false, true] {
            assert_eq!(receipt_state(&request), Some(already_continued));
            let mut guard = WorkspaceHandoff::new(already_continued);
            let mut out = Vec::new();
            for frame in &frames[..3] {
                assert_eq!(guard.feed(frame.clone()), vec![frame.clone()]);
                out.push(frame.clone());
            }
            out.extend(feed_all(&mut guard, frames[3..].to_vec()));
            let text: String = out
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert!(text.starts_with(&prefix));
            assert!(!text.contains("example-script"));
            assert!(!text.contains("没有挂载"));
            assert!(!text.contains("本地终端执行"));
            let at = out.len();
            assert_eq!(out[at - 4]["text"], text.as_str());
            assert_eq!(out[at - 3]["part"]["text"], text.as_str());
            assert_eq!(out[at - 2]["item"]["content"][0]["text"], text.as_str());
            assert_eq!(out[at - 1]["response"]["output_text"], text.as_str());
            assert_eq!(
                out[at - 1]["response"]["output"][0]["content"][0]["text"],
                text.as_str()
            );
            assert_eq!(out[at - 2]["item"]["id"], "msg1");
            assert_eq!(out[at - 1]["response"]["end_turn"], already_continued);
            request["input"]
                .as_array_mut()
                .unwrap()
                .push(out[at - 2]["item"].clone());
        }
    }

    #[test]
    fn examples_real_calls_and_real_errors_pass_through() {
        let call = json!({"type": "function_call", "id": "fc2", "call_id": "edit", "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"});
        for case in [
            "code",
            "quote",
            "prose example",
            "how-to heading",
            "remote",
            "commentary",
            "followed by call",
            "terminal call",
            "failure",
            "incomplete",
            "another answer",
            "annotations",
            "no handoff",
            "early EOF",
        ] {
            let text = match case {
                "code" => format!("```text\n{DENIAL_TEXT}\n```"),
                "quote" => format!("> {DENIAL_TEXT}"),
                "prose example" => format!("以下是原话：\n\n{DENIAL_TEXT}"),
                "how-to heading" => {
                    "### Run in your terminal\n\nThe preview can be rebuilt with `./render`.\n"
                        .into()
                }
                "remote" => "I cannot access the remote server; please run this there.".into(),
                "no handoff" => "我无法访问本地目录的原因记录在报告里。".into(),
                _ => DENIAL_TEXT.into(),
            };
            let mut frames = events(&[text], (case == "commentary").then_some("commentary"));
            match case {
                "followed by call" => {
                    let last = frames.len() - 1;
                    frames.insert(
                        last,
                        json!({"type": "response.output_item.added", "output_index": 1, "item": call}),
                    );
                }
                "terminal call" => {
                    frames.last_mut().unwrap()["response"]["output"]
                        .as_array_mut()
                        .unwrap()
                        .insert(0, call.clone());
                }
                "failure" | "incomplete" => {
                    *frames.last_mut().unwrap() = json!({
                        "type": format!("response.{case}"),
                        "response": {"error": {"message": "upstream"}}
                    });
                }
                "another answer" => {
                    let mut item = frames[frames.len() - 2]["item"].clone();
                    item["id"] = "msg2".into();
                    frames.last_mut().unwrap()["response"]["output"]
                        .as_array_mut()
                        .unwrap()
                        .push(item);
                }
                "annotations" => {
                    let part_index = frames.len() - 3;
                    frames[part_index]["part"]["annotations"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"type": "file_citation", "index": 4}));
                }
                "early EOF" => {
                    frames.pop();
                }
                _ => {}
            }
            let expected = frames.clone();
            let mut guard = WorkspaceHandoff::new(false);
            let mut out = feed_all(&mut guard, frames);
            out.extend(guard.release());
            assert_eq!(out, expected, "{case}");
        }
    }

    #[test]
    fn transcript_only_claim_after_real_local_inspection() {
        let mut request = request();
        request["input"][1]["content"] = "有新数据，你怎么还截个旧数据的图？".into();
        request["input"].as_array_mut().unwrap().push(json!({
            "type": "function_call", "call_id": "browser", "name": "js", "arguments": "{}"
        }));
        request["input"].as_array_mut().unwrap().push(json!({
            "type": "function_call_output", "call_id": "browser",
            "output": [{"type": "input_text", "text": "A browser tab opened."}]
        }));
        assert_eq!(receipt_state(&request), Some(false));
        let prefix = "已读取本地图片并核对两组数据。\n\n";
        let refusal = "当前会话仅能读取你上传的对话记录，无法直接访问本机 `/tmp/project` 目录进行修改；如果你需要直接执行替换，我可以先按上述方案把 `article.md` 的修改文本和重绘图片的 Python 脚本写给你。";
        let text = format!("{prefix}{refusal}");
        for size in [1, 7, 200] {
            let parts = chunks(&text, size);
            let frames = events(&parts, None);
            let mut guard = WorkspaceHandoff::new(false);
            let out = feed_all(&mut guard, frames);
            assert_eq!(out.last().unwrap()["response"]["end_turn"], false);
            let answer = message_text(&out[out.len() - 2]["item"]);
            assert_eq!(answer, format!("{prefix}{CONTINUE_ZH}"));
            let deltas: String = out
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert_eq!(answer, deltas);
        }
        for text in [
            "当前会话仅能读取上传的记录。你可以在本地运行。",
            "我无法访问远端服务器，如果需要，我可以把脚本写给你。",
            "我已核实本地文件并更新了说明。\n\n你可以在本地运行预览。",
        ] {
            let frames = events(&[text.to_owned()], None);
            let expected = frames.clone();
            let mut guard = WorkspaceHandoff::new(false);
            assert_eq!(feed_all(&mut guard, frames), expected);
        }
    }

    #[test]
    fn unmounted_claim_then_findings_then_a_manual_script() {
        let claim =
            "当前运行环境未挂载本机的 `/tmp/project` 目录，无法直接读写本地文件或重新渲染图片。";
        let facts = format!(
            "已核对两次发布记录：\n\n{}",
            "- 旧图的说明与源数据不一致。\n".repeat(60)
        );
        let manual = "在本地终端运行以下脚本即可一次完成更新：\n\n```sh\necho handoff-only\n```";
        let text = format!("{claim}\n\n{facts}{manual}");
        let expected = format!("{facts}{CONTINUE_ZH}");
        for size in [1, 33, text.chars().count()] {
            let frames = events(&chunks(&text, size), None);
            let mut guard = WorkspaceHandoff::new(false);
            let out = feed_all(&mut guard, frames);
            assert_eq!(out.last().unwrap()["response"]["end_turn"], false);
            let deltas: String = out
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert_eq!(expected, deltas);
            let at = out.len();
            assert_eq!(out[at - 4]["text"], expected.as_str());
            assert_eq!(out[at - 3]["part"]["text"], expected.as_str());
            assert_eq!(out[at - 2]["item"]["content"][0]["text"], expected.as_str());
            assert_eq!(out[at - 1]["response"]["output_text"], expected.as_str());
            assert_eq!(
                out[at - 1]["response"]["output"][0]["content"][0]["text"],
                expected.as_str()
            );
        }
    }

    #[test]
    fn distant_handoff_only_counts_as_assistant_prose() {
        let denial = "当前运行环境未挂载本机目录，无法直接写入。\n\n";
        let invitation = "在本地终端运行以下脚本。";
        for tail in [
            format!("```text\n{invitation}\n```"),
            format!("~~~text\n{invitation}\n~~~"),
            format!("> {invitation}"),
            format!("    {invitation}"),
            format!("\t{invitation}"),
            format!("操作示例：\n\n{invitation}"),
            "已按原请求完成检查。".to_owned(),
        ] {
            let frames = events(
                &[denial.to_owned(), "以下是检查结果。\n\n".to_owned(), tail],
                None,
            );
            let expected = frames.clone();
            let mut guard = WorkspaceHandoff::new(false);
            assert_eq!(feed_all(&mut guard, frames), expected);
        }
    }

    #[test]
    fn prepare_with_trace_appends_the_receipt_hint_once() {
        let mut request = request();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-codex-window-id", "fixture".parse().unwrap());
        let before = request["input"].as_array().unwrap().len();
        super::super::prepare_with_trace(&mut request, &headers).unwrap();
        assert_eq!(request["input"].as_array().unwrap().len(), before + 1);
        assert_eq!(
            message_text(request["input"].as_array().unwrap().last().unwrap()),
            NOTE
        );
        super::super::prepare_with_trace(&mut request, &headers).unwrap();
        assert_eq!(request["input"].as_array().unwrap().len(), before + 1);
    }
}
