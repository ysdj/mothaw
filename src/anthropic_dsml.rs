//! DeepSeek's native tool-call markup, on the Anthropic Messages wire.
//!
//! DeepSeek-V4 answers a tool request with its own markup instead of structured
//! `tool_calls`:
//!
//! ```text
//! <｜｜DSML｜｜ calls>
//! <｜｜DSML｜｜ invoke name="Bash">
//! <｜｜DSML｜｜ parameter name="command" string="true">sed -n '1,80p' x</｜｜DSML｜｜ parameter>
//! </｜｜DSML｜｜ invoke>
//! </｜｜DSML｜｜ calls>
//! ```
//!
//! On the Responses wire this proxy already reads that markup and turns it
//! into `function_call` items. The Anthropic Messages wire had no such path:
//! the markup arrived as `content_block_delta` text, so the client rendered a
//! tool call it could not execute and the turn stopped on prose that looked
//! like XML.
//!
//! This module holds the markup back from the reader while it streams and
//! hands it over as real `tool_use` blocks once a block closes. A fenced code
//! example is content, not a call: a thread discussing this format must not
//! have its example executed.

use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// The delimiters. `\u{ff5c}` is the fullwidth vertical bar DeepSeek uses.
const DSML: &str = "\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";
/// The trace a rewritten answer reports, so "no markup" and "nothing ran" are
/// distinguishable from the host's log.
pub(crate) const TRACE_EVENT: &str = "anthropic_dsml_rewritten";

pub(crate) const CALLS_START: &str = "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} calls>";
pub(crate) const CALLS_END: &str = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} calls>";
const INVOKE_END: &str = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} invoke>";
const PARAMETER_END: &str = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} parameter>";

static INVOKE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?is)<{m}\s*invoke\s+name="([^"]+)"\s*>(.*?)</{m}\s*invoke\s*>"#,
        m = DSML
    ))
    .unwrap()
});
static PARAMETER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?is)<{m}\s*parameter\s+name="([^"]+)"(\s+[^>]*)?>(.*?)</{m}\s*parameter\s*>"#,
        m = DSML
    ))
    .unwrap()
});
static CALLS_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?is)<{m}\s*calls>.*?</{m}\s*calls>", m = DSML)).unwrap()
});
static CALLS_TAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?is)<{m}\s*calls>.*\z", m = DSML)).unwrap());
static CALLS_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?is)<{m}\s*calls>", m = DSML)).unwrap());
static CODE_SPAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(```[\s\S]*?```|`[^`\n]*`)").unwrap());
static OPENING_FENCE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(`{3,})").unwrap());
static ANY_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"</?{m}\s*(?:calls|invoke|parameter)\b[^>]*>",
        m = DSML
    ))
    .unwrap()
});
static STRING_FALSE_ATTR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bstring="false""#).unwrap());
static SPACE_BEFORE_NEWLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+\n").unwrap());
static MANY_NEWLINES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

fn decode_entity(entity: &str) -> Option<char> {
    let named = match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    let digits = entity.strip_prefix('#')?;
    let value = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse::<u32>().ok()?,
    };
    char::from_u32(value)
}

fn html_unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < text.len() {
        if text.as_bytes()[index] == b'&' {
            let window = (index + 32).min(text.len());
            if let Some(offset) = text[index..window].find(';')
                && let Some(value) = decode_entity(&text[index + 1..index + offset])
            {
                out.push(value);
                index += offset + 1;
                continue;
            }
        }
        let ch = text[index..].chars().next().expect("index inside text");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default()
}

/// Split on Markdown code spans, keeping the spans as odd entries.
fn code_parts(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut last = 0usize;
    for span in CODE_SPAN_RE.find_iter(text) {
        parts.push(text[last..span.start()].to_owned());
        parts.push(span.as_str().to_owned());
        last = span.end();
    }
    parts.push(text[last..].to_owned());
    parts
}

/// Every DSML call in `text` as a Messages `tool_use` block.
///
/// `input` is the parsed parameter map: `string="false"` marks a parameter
/// whose body is a JSON value rather than the model's prose, and a body that
/// is not JSON after all stays the string it is.
pub(crate) fn parse_tool_calls(text: &str) -> Vec<Value> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut calls: Vec<Value> = Vec::new();
    let parts = code_parts(text);
    let mut index = 0usize;
    while index < parts.len() {
        let segment = &parts[index];
        let mut blocks: Vec<String> = CALLS_BLOCK_RE
            .find_iter(segment)
            .map(|found| found.as_str().to_owned())
            .collect();
        if blocks.is_empty() {
            // An unterminated block is still a call: the route stopped writing
            // it, so what arrived is all there is.
            if let Some(tail) = CALLS_TAIL_RE.find(segment) {
                blocks.push(tail.as_str().to_owned());
            }
        }
        for block in blocks {
            for invoke in INVOKE_RE.captures_iter(&block) {
                let name = html_unescape(invoke.get(1).map(|value| value.as_str()).unwrap_or(""));
                let name = name.trim();
                if name.is_empty() {
                    continue;
                }
                let mut arguments = Map::new();
                let body = invoke.get(2).map(|value| value.as_str()).unwrap_or("");
                for parameter in PARAMETER_RE.captures_iter(body) {
                    let key =
                        html_unescape(parameter.get(1).map(|value| value.as_str()).unwrap_or(""));
                    let key = key.trim().to_owned();
                    let raw_value =
                        html_unescape(parameter.get(3).map(|value| value.as_str()).unwrap_or(""));
                    let attributes = parameter.get(2).map(|value| value.as_str()).unwrap_or("");
                    let value = if STRING_FALSE_ATTR_RE.is_match(attributes) {
                        serde_json::from_str::<Value>(&raw_value)
                            .unwrap_or(Value::String(raw_value))
                    } else {
                        Value::String(raw_value)
                    };
                    arguments.insert(key, value);
                }
                let id = format!("toolu_dsml_{}_{}", now_ns(), calls.len());
                calls.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": Value::Object(arguments),
                }));
            }
        }
        index += 2;
    }
    calls
}

/// `text` with every DSML tag removed, fenced examples left alone.
pub(crate) fn strip_tool_calls(text: &str) -> String {
    if text.is_empty() {
        return text.to_owned();
    }
    let mut parts = code_parts(text);
    let mut index = 0usize;
    while index < parts.len() {
        let segment = parts[index].clone();
        let mut cleaned = CALLS_BLOCK_RE.replace_all(&segment, "").into_owned();
        // A block that never closed is still a block: everything from its
        // opening tag to the end of the text is the call.
        cleaned = CALLS_TAIL_RE.replace_all(&cleaned, "").into_owned();
        // Whatever tag survived is dangling -- neither an opener nor a loner
        // closer is text.
        cleaned = ANY_TAG_RE.replace_all(&cleaned, "").into_owned();
        if cleaned != segment {
            let trimmed = cleaned.trim();
            if trimmed == "." || trimmed == "。" {
                cleaned.clear();
            }
        }
        parts[index] = cleaned;
        index += 2;
    }
    let cleaned = parts.concat();
    if cleaned == text {
        return text.to_owned();
    }
    let cleaned = SPACE_BEFORE_NEWLINE_RE
        .replace_all(&cleaned, "\n")
        .into_owned();
    MANY_NEWLINES_RE.replace_all(&cleaned, "\n\n").into_owned()
}

/// Replace DeepSeek's markup in a whole-body Messages answer with the
/// `tool_use` blocks a client executes.
///
/// This is the non-streaming half of the same rule: an answer that was only
/// the call has no text block left, prose around the call survives, and the
/// turn's `stop_reason` names what the client is being given.
pub(crate) fn lift_message_tool_calls(message: &mut Value) -> bool {
    let Some(object) = message.as_object_mut() else {
        return false;
    };
    if !object.get("content").is_some_and(Value::is_array) {
        return false;
    }
    let original = object
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .expect("content is an array");
    let mut lifted = Vec::with_capacity(original.len());
    let mut calls = Vec::new();
    for block in original.iter().cloned() {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            lifted.push(block);
            continue;
        }
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            lifted.push(block);
            continue;
        };
        if !has_tool_calls(text) {
            lifted.push(block);
            continue;
        }
        calls.extend(parse_tool_calls(text));
        let cleaned = strip_tool_calls(text);
        if !cleaned.trim().is_empty() {
            let mut block = block;
            block["text"] = Value::String(cleaned);
            lifted.push(block);
        }
    }
    if calls.is_empty() {
        object.insert("content".into(), Value::Array(original));
        return false;
    }
    for call in calls {
        lifted.push(json!({
            "type": "tool_use",
            "id": call["id"],
            "name": call["name"],
            "input": call["input"],
        }));
    }
    object.insert("content".into(), Value::Array(lifted));
    if object
        .get("stop_reason")
        .and_then(Value::as_str)
        .is_none_or(|reason| reason.is_empty() || reason == "end_turn")
    {
        object.insert("stop_reason".into(), json!("tool_use"));
    }
    true
}

fn trailing_run_length(text: &str, character: char, limit: usize) -> usize {
    let mut count = 0usize;
    for found in text.chars().rev() {
        if found != character || count >= limit {
            break;
        }
        count += 1;
    }
    count
}

fn pending_fence_length(text: &str) -> usize {
    let count = trailing_run_length(text, '`', 3);
    if count == 0 {
        return 0;
    }
    let before = &text[..text.len() - count];
    if !before.is_empty() && !before.ends_with('\n') {
        return 0;
    }
    count
}

fn pending_prefix_length(text: &str, marker: &str) -> usize {
    let lowered: Vec<char> = text.to_lowercase().chars().collect();
    let target: Vec<char> = marker.to_lowercase().chars().collect();
    let max = lowered.len().min(target.len().saturating_sub(1));
    for length in (1..=max).rev() {
        if target.starts_with(&lowered[lowered.len() - length..]) {
            return length;
        }
    }
    0
}

fn chars_equal_case_insensitive(a: char, b: char) -> bool {
    a == b || (a.is_ascii() && b.is_ascii() && a.eq_ignore_ascii_case(&b))
}

/// Byte offset of the first case-insensitive occurrence of `needle`.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    for (index, _) in haystack.char_indices() {
        let mut matched = true;
        let mut source = haystack[index..].chars();
        for expected in needle.chars() {
            match source.next() {
                Some(found) if chars_equal_case_insensitive(found, expected) => {}
                _ => {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            return Some(index);
        }
    }
    None
}

fn split_last_chars(text: &str, keep: usize) -> (&str, &str) {
    if keep == 0 {
        return (text, "");
    }
    let total = text.chars().count();
    if keep >= total {
        return ("", text);
    }
    let split = text
        .char_indices()
        .nth(total - keep)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    (&text[..split], &text[split..])
}

fn find_after_char_offset(text: &str, needle: &str, start_chars: usize) -> Option<usize> {
    for (index, _) in text.match_indices(needle) {
        if text[..index].chars().count() >= start_chars {
            return Some(index);
        }
    }
    None
}

/// Hold DSML markup back from a Messages stream and hand it over as calls.
///
/// The stream is split into text the client should see and calls it should
/// execute. A block can arrive in any number of deltas, so nothing that might
/// be the start of one is emitted until it is resolved.
#[derive(Default)]
pub(crate) struct MessageStreamFilter {
    buffer: String,
    inside: bool,
    hidden: Vec<String>,
    calls: Vec<Value>,
    fences: Vec<String>,
    saw_marker: bool,
}

impl MessageStreamFilter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn feed(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        self.buffer.push_str(text);
        let mut visible = String::new();
        while !self.buffer.is_empty() {
            if self.inside {
                if let Some(end) = find_ci(&self.buffer, CALLS_END) {
                    let block_end = end + CALLS_END.len();
                    let block = format!("{}{}", self.hidden.concat(), &self.buffer[..block_end]);
                    self.calls.extend(parse_tool_calls(&block));
                    self.hidden.clear();
                    self.buffer = self.buffer[block_end..].to_owned();
                    self.inside = false;
                    continue;
                }
                let keep = pending_prefix_length(&self.buffer, CALLS_END);
                let (captured, rest) = split_last_chars(&self.buffer, keep);
                if !captured.is_empty() {
                    self.hidden.push(captured.to_owned());
                }
                self.buffer = rest.to_owned();
                break;
            }
            if let Some(closing) = self.fences.last().cloned() {
                // An open example is checked first, and it wins over a marker
                // in the same buffer: the text inside a fence is what the
                // thread is quoting, not what it called.
                let closing_chars = closing.chars().count();
                if let Some(index) = find_after_char_offset(&self.buffer, &closing, closing_chars) {
                    let end = index + closing.len();
                    visible.push_str(&self.buffer[..end]);
                    self.buffer = self.buffer[end..].to_owned();
                    self.fences.pop();
                    continue;
                }
                let keep = trailing_run_length(&self.buffer, '`', closing_chars);
                if keep > 0 {
                    let (head, tail) = split_last_chars(&self.buffer, keep);
                    visible.push_str(head);
                    self.buffer = tail.to_owned();
                    break;
                }
                visible.push_str(&self.buffer);
                self.buffer.clear();
                break;
            }
            // A fence that opens before any marker in this buffer decides the
            // whole buffer: what follows belongs to the example.
            let fence = OPENING_FENCE_RE.captures(&self.buffer).map(|captures| {
                let whole = captures.get(0).expect("full match");
                (
                    whole.start(),
                    whole.end(),
                    captures.get(1).expect("backtick run").as_str().to_owned(),
                )
            });
            let marker_start = find_ci(&self.buffer, CALLS_START);
            if let Some((fence_start, fence_end, run)) = fence
                && (marker_start.is_none() || fence_start < marker_start.unwrap())
            {
                visible.push_str(&self.buffer[..fence_end]);
                self.buffer = self.buffer[fence_end..].to_owned();
                self.fences.push(run);
                continue;
            }
            if let Some(start) = marker_start {
                self.saw_marker = true;
                visible.push_str(&self.buffer[..start]);
                self.buffer = self.buffer[start..].to_owned();
                self.inside = true;
                self.hidden.clear();
                continue;
            }
            if let Some((index, end)) = self.orphan_tag() {
                visible.push_str(&self.buffer[..index]);
                self.buffer = self.buffer[end..].to_owned();
                continue;
            }
            let keep = [
                pending_prefix_length(&self.buffer, CALLS_START),
                pending_prefix_length(&self.buffer, "<"),
                pending_prefix_length(&self.buffer, CALLS_END),
                pending_prefix_length(&self.buffer, INVOKE_END),
                pending_prefix_length(&self.buffer, PARAMETER_END),
                pending_fence_length(&self.buffer),
            ]
            .into_iter()
            .max()
            .unwrap_or(0);
            if keep > 0 {
                let (head, tail) = split_last_chars(&self.buffer, keep);
                visible.push_str(head);
                self.buffer = tail.to_owned();
                break;
            }
            visible.push_str(&self.buffer);
            self.buffer.clear();
        }
        visible
    }

    fn orphan_tag(&self) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for marker in [CALLS_END, INVOKE_END, PARAMETER_END] {
            let Some(index) = find_ci(&self.buffer, marker) else {
                continue;
            };
            let end = index + marker.len();
            if best.is_none_or(|(best_index, _)| index < best_index) {
                best = Some((index, end));
            }
        }
        best
    }

    /// The visible text left over once the stream has ended.
    pub(crate) fn drain(&mut self) -> String {
        if self.inside {
            let block = format!("{}{}", self.hidden.concat(), self.buffer);
            let parsed = parse_tool_calls(&block);
            self.calls.extend(parsed);
            self.hidden.clear();
            self.buffer.clear();
            self.inside = false;
            return String::new();
        }
        std::mem::take(&mut self.buffer)
    }

    /// The calls parsed so far, without consuming them.
    #[allow(dead_code)]
    pub(crate) fn calls_parsed(&self) -> Vec<Value> {
        self.calls.clone()
    }

    pub(crate) fn take_calls(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.calls)
    }

    pub(crate) fn saw_marker(&self) -> bool {
        self.saw_marker
    }
}

/// One Anthropic Messages stream rewritten on the wire.
///
/// This is the port of `anthropic_sse.MessagesSseRewriter`: the search lead
/// blocks a request already ran are published before the answer's own blocks,
/// every upstream block index moves past them, `text_delta` frames pass
/// through the DSML filter, and the calls the filter collected become real
/// `tool_use` blocks before the answer's terminal frames.
pub(crate) struct MessagesSseRewriter {
    filter: MessageStreamFilter,
    lead_blocks: Vec<Value>,
    search_requests: usize,
    index_offset: usize,
    open_blocks: Vec<i64>,
    pending: Vec<u8>,
    flushed: bool,
    parsed_calls: usize,
    text_frames: usize,
    drained_tail_chars: usize,
    yielded: std::collections::BTreeMap<String, usize>,
    claude_auto_mode: Option<bool>,
    tool_use_ids: Vec<String>,
}

impl MessagesSseRewriter {
    pub(crate) fn new(lead_blocks: Vec<Value>) -> Self {
        let lead_blocks = lead_blocks
            .into_iter()
            .filter(Value::is_object)
            .collect::<Vec<_>>();
        let search_requests = lead_blocks
            .iter()
            .filter(|block| {
                block.get("type").and_then(Value::as_str) == Some("web_search_tool_result")
            })
            .count();
        Self {
            filter: MessageStreamFilter::new(),
            lead_blocks,
            search_requests,
            index_offset: 0,
            open_blocks: Vec::new(),
            pending: Vec::new(),
            flushed: false,
            parsed_calls: 0,
            text_frames: 0,
            drained_tail_chars: 0,
            yielded: std::collections::BTreeMap::new(),
            claude_auto_mode: None,
            tool_use_ids: Vec::new(),
        }
    }

    pub(crate) fn claude_auto_mode(mut self, on: bool) -> Self {
        self.claude_auto_mode = Some(on);
        self
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((length, separator)) =
            crate::messages_web_search::next_separator(&self.pending)
        {
            let raw = self.pending[..length + separator].to_vec();
            let block = self.pending[..length].to_vec();
            self.pending.drain(..length + separator);
            out.extend(self.handle_block(&block, Some(raw)));
        }
        self.record_yielded(&out);
        out
    }

    pub(crate) fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.pending.iter().any(|byte| !byte.is_ascii_whitespace()) {
            let block = std::mem::take(&mut self.pending);
            out.extend(self.handle_block(&block, None));
        }
        self.pending.clear();
        if !self.flushed {
            self.flushed = true;
            let tail = self.filter.drain();
            self.drained_tail_chars = tail.chars().count();
            if !tail.is_empty() {
                out.push(crate::messages_web_search::sse_block(&json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": tail},
                })));
            }
            out.extend(self.closing_events());
        }
        self.record_yielded(&out);
        out
    }

    pub(crate) fn calls_parsed(&self) -> usize {
        self.parsed_calls
    }

    pub(crate) fn saw_marker(&self) -> bool {
        self.filter.saw_marker()
    }

    pub(crate) fn text_frames(&self) -> usize {
        self.text_frames
    }

    pub(crate) fn drained_tail_chars(&self) -> usize {
        self.drained_tail_chars
    }

    pub(crate) fn yielded(&self) -> Value {
        Value::Object(
            self.yielded
                .iter()
                .map(|(kind, count)| (kind.clone(), json!(count)))
                .collect(),
        )
    }

    fn record_yielded(&mut self, frames: &[Vec<u8>]) {
        for frame in frames {
            let kind = crate::messages_web_search::event_json(frame)
                .and_then(|payload| {
                    payload
                        .get("type")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "message".to_owned());
            *self.yielded.entry(kind).or_insert(0) += 1;
        }
    }

    fn handle_block(&mut self, block: &[u8], raw: Option<Vec<u8>>) -> Vec<Vec<u8>> {
        let original = vec![raw.unwrap_or_else(|| block.to_vec())];
        let Some(mut payload) = crate::messages_web_search::event_json(block) else {
            return original;
        };
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if event_type == "message_start" {
            let mut out = original;
            out.extend(self.lead_events(&payload));
            return out;
        }
        let shifted_payload = self.with_index_offset(&payload);
        if let Some(shifted) = shifted_payload.as_ref() {
            payload = shifted.clone();
        }
        let original = if shifted_payload.is_some() {
            vec![crate::messages_web_search::sse_block(&payload)]
        } else {
            original
        };
        match event_type.as_str() {
            "content_block_start" => {
                if payload["content_block"]["type"] == "tool_use"
                    && let Some(id) = payload["content_block"]["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                    && !self.tool_use_ids.iter().any(|known| known == id)
                {
                    self.tool_use_ids.push(id.to_owned());
                }
                if let Some(index) = payload.get("index").and_then(Value::as_i64)
                    && !self.open_blocks.contains(&index)
                {
                    self.open_blocks.push(index);
                }
                original
            }
            "content_block_stop" => {
                if let Some(index) = payload.get("index").and_then(Value::as_i64) {
                    self.open_blocks.retain(|open| *open != index);
                }
                original
            }
            "content_block_delta" => self.handle_delta(&payload, original),
            "message_delta" => {
                let original_payload = payload.clone();
                let calls = self.filter.calls_parsed().len();
                let mut out = self.closing_events();
                let mut final_payload = payload;
                if calls > 0 {
                    final_payload = with_tool_use_stop_reason(final_payload);
                }
                let final_payload = self.with_search_usage(final_payload);
                let final_payload = self.apply_claude_auto_mode(final_payload);
                if final_payload != original_payload || shifted_payload.is_some() {
                    out.push(crate::messages_web_search::sse_block(&final_payload));
                } else {
                    out.extend(original);
                }
                out
            }
            _ => original,
        }
    }

    fn handle_delta(&mut self, payload: &Value, original: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        let Some(delta) = payload.get("delta").and_then(Value::as_object) else {
            return original;
        };
        if delta.get("type").and_then(Value::as_str) != Some("text_delta") {
            return original;
        }
        let Some(text) = delta.get("text").and_then(Value::as_str) else {
            return original;
        };
        if text.is_empty() {
            return original;
        }
        self.text_frames += 1;
        let visible = self.filter.feed(text);
        let total_calls = self.filter.calls_parsed().len();
        self.parsed_calls = self.parsed_calls.max(total_calls);
        if visible == text {
            return original;
        }
        if visible.is_empty() {
            return Vec::new();
        }
        let mut rewritten = payload.clone();
        rewritten["delta"]["text"] = Value::String(visible);
        vec![crate::messages_web_search::sse_block(&rewritten)]
    }

    fn lead_events(&mut self, payload: &Value) -> Vec<Vec<u8>> {
        if self.lead_blocks.is_empty() || self.index_offset != 0 {
            return Vec::new();
        }
        let initial = payload
            .get("message")
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array);
        if initial.is_some_and(|content| !content.is_empty()) {
            self.lead_blocks.clear();
            return Vec::new();
        }
        let blocks = self.lead_blocks.clone();
        let mut out = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            out.extend(crate::messages_web_search::lead_block_events(index, block));
        }
        self.index_offset = blocks.len();
        out
    }

    fn with_index_offset(&self, payload: &Value) -> Option<Value> {
        if self.index_offset == 0 {
            return None;
        }
        let index = payload.get("index").and_then(Value::as_i64)?;
        let mut shifted = payload.clone();
        shifted.as_object_mut()?.insert(
            "index".into(),
            Value::Number((index + self.index_offset as i64).into()),
        );
        Some(shifted)
    }

    fn with_search_usage(&self, mut payload: Value) -> Value {
        if self.search_requests == 0 {
            return payload;
        }
        let Some(usage) = payload.get_mut("usage").and_then(Value::as_object_mut) else {
            return payload;
        };
        if usage.contains_key("server_tool_use") {
            return payload;
        }
        usage.insert(
            "server_tool_use".into(),
            json!({"web_search_requests": self.search_requests}),
        );
        payload
    }

    fn apply_claude_auto_mode(&mut self, mut payload: Value) -> Value {
        if self.claude_auto_mode != Some(true) {
            return payload;
        }
        crate::claude_auto_mode::ensure_delta(&mut payload, &self.tool_use_ids);
        payload
    }

    fn closing_events(&mut self) -> Vec<Vec<u8>> {
        let calls = self.filter.take_calls();
        self.parsed_calls = self.parsed_calls.max(calls.len());
        if calls.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for index in std::mem::take(&mut self.open_blocks) {
            out.push(crate::messages_web_search::sse_block(
                &json!({"type": "content_block_stop", "index": index}),
            ));
        }
        for (offset, call) in calls.iter().enumerate() {
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty())
                && !self.tool_use_ids.iter().any(|known| known == id)
            {
                self.tool_use_ids.push(id.to_owned());
            }
            let index = 900 + offset;
            out.push(crate::messages_web_search::sse_block(&json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": "tool_use",
                    "id": call["id"],
                    "name": call["name"],
                    "input": {},
                },
            })));
            out.push(crate::messages_web_search::sse_block(&json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": serde_json::to_string(&call["input"]).unwrap_or_else(|_| "{}".into()),
                },
            })));
            out.push(crate::messages_web_search::sse_block(
                &json!({"type": "content_block_stop", "index": index}),
            ));
        }
        out
    }
}

fn with_tool_use_stop_reason(mut payload: Value) -> Value {
    let Some(delta) = payload.get_mut("delta").and_then(Value::as_object_mut) else {
        return payload;
    };
    let stop_reason = delta.get("stop_reason").and_then(Value::as_str);
    if stop_reason.is_none_or(|reason| reason.is_empty() || reason == "end_turn") {
        delta.insert("stop_reason".into(), json!("tool_use"));
    }
    payload
}

/// Wrap a Messages SSE byte stream with the search lead blocks and the DSML
/// filter, recording one route trace when the answer carried markup.
pub(crate) fn rewrite_messages_sse<S>(
    stream: S,
    lead_blocks: Vec<Value>,
    claude_auto_mode: bool,
    app: crate::Shared,
    trace_request: Value,
    model: String,
    route_id: String,
    route_key: Value,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send + 'static
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send + 'static,
{
    async_stream::stream! {
        use futures_util::StreamExt;
        let mut inner = Box::pin(stream);
        let mut rewriter = MessagesSseRewriter::new(lead_blocks).claude_auto_mode(claude_auto_mode);
        while let Some(item) = inner.next().await {
            match item {
                Ok(bytes) => {
                    for frame in rewriter.feed(&bytes) {
                        yield Ok(axum::body::Bytes::from(frame));
                    }
                }
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        for frame in rewriter.finish() {
            yield Ok(axum::body::Bytes::from(frame));
        }
        let rewritten = rewriter.saw_marker()
            || rewriter.calls_parsed() > 0
            || rewriter.drained_tail_chars() > 0;
        if rewritten {
            app.activity.record(
                "route-trace",
                crate::gateway::anthropic_dsml_trace(
                    &trace_request,
                    TRACE_EVENT,
                    json!({
                        "model": model,
                        "deployment_id": route_id,
                        "route_key": route_key,
                        "stream": true,
                        "frames": rewriter.text_frames(),
                        "calls": rewriter.calls_parsed(),
                        "marker": rewriter.saw_marker(),
                        "tail": rewriter.drained_tail_chars(),
                        "yielded": rewriter.yielded(),
                    }),
                ),
            );
        }
    }
}

/// Whether `text` carries a DSML call outside a fenced example.
pub(crate) fn has_tool_calls(text: &str) -> bool {
    if !text.contains(CALLS_START) {
        return false;
    }
    CALLS_BLOCK_RE.is_match(text) || CALLS_OPEN_RE.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One call, spelled the way the live route spelled it.
    const CALL: &str = concat!(
        "\n\n<｜｜DSML｜｜ calls>\n",
        "<｜｜DSML｜｜ invoke name=\"Bash\">\n",
        "<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">sed -n '1,80p' /tmp/x</｜｜DSML｜｜ parameter>\n",
        "</｜｜DSML｜｜ invoke>\n",
        "</｜｜DSML｜｜ calls>"
    );

    const LIVE_CALL: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"Bash\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">sed -n '1,80p' /tmp/x</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    fn feed_in_steps(text: &str, step: usize) -> (String, Vec<Value>) {
        let mut stream = MessageStreamFilter::new();
        let mut visible = String::new();
        let chars: Vec<char> = text.chars().collect();
        let mut index = 0usize;
        while index < chars.len() {
            let end = (index + step).min(chars.len());
            let chunk: String = chars[index..end].iter().collect();
            visible.push_str(&stream.feed(&chunk));
            index = end;
        }
        visible.push_str(&stream.drain());
        (visible, stream.take_calls())
    }

    #[test]
    fn a_call_becomes_a_tool_use_block() {
        let calls = parse_tool_calls(CALL);
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call["type"], "tool_use");
        assert_eq!(call["name"], "Bash");
        assert_eq!(call["input"]["command"], "sed -n '1,80p' /tmp/x");
        assert!(call["id"].as_str().unwrap().starts_with("toolu_dsml_"));
    }

    #[test]
    fn a_json_parameter_is_decoded() {
        let text = "<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"Read\"><｜｜DSML｜｜ parameter name=\"limit\" string=\"false\">50</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls[0]["input"]["limit"], 50);
    }

    #[test]
    fn a_parameter_that_is_not_json_stays_text() {
        let text = "<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"Bash\"><｜｜DSML｜｜ parameter name=\"command\" string=\"false\">not json</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls[0]["input"]["command"], "not json");
    }

    #[test]
    fn several_calls_in_one_block() {
        let text = "<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"Read\"><｜｜DSML｜｜ parameter name=\"file_path\">/a</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke><｜｜DSML｜｜ invoke name=\"Read\"><｜｜DSML｜｜ parameter name=\"file_path\">/b</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>";
        let calls = parse_tool_calls(text);
        let paths: Vec<&Value> = calls
            .iter()
            .map(|call| &call["input"]["file_path"])
            .collect();
        assert_eq!(paths, vec![&json!("/a"), &json!("/b")]);
    }

    #[test]
    fn a_fenced_example_is_not_a_call() {
        let text = format!("Here is the format:\n\n```\n{CALL}\n```\n");
        assert!(parse_tool_calls(&text).is_empty());
    }

    #[test]
    fn an_inline_code_example_is_not_a_call() {
        let text = format!("Write `{CALLS_START}` to open a block.");
        assert!(parse_tool_calls(&text).is_empty());
    }

    #[test]
    fn entities_are_unescaped() {
        let text = "<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"Bash\"><｜｜DSML｜｜ parameter name=\"command\">a &amp;&amp; b</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls[0]["input"]["command"], "a && b");
    }

    #[test]
    fn the_markup_leaves_no_residue() {
        let cleaned = strip_tool_calls(&format!("Here you go:{CALL}"));
        assert_eq!(cleaned, "Here you go:\n\n");
        assert!(!cleaned.contains("DSML"));
    }

    #[test]
    fn an_unterminated_block_is_still_removed() {
        let cleaned = strip_tool_calls("text\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=");
        assert_eq!(cleaned, "text\n");
    }

    #[test]
    fn a_fenced_example_survives() {
        let text = format!("```\n{CALL}\n```");
        assert_eq!(strip_tool_calls(&text), text);
    }

    #[test]
    fn no_delta_ever_shows_a_partial_tag() {
        for step in 1..24 {
            let (visible, calls) = feed_in_steps(&format!("Answer:{CALL}"), step);
            assert_eq!(visible, "Answer:\n\n", "step={step}");
            assert_eq!(calls.len(), 1, "step={step}");
            assert_eq!(calls[0]["name"], "Bash", "step={step}");
        }
    }

    #[test]
    fn no_partial_tag_leaks_for_any_split_inside_the_markup() {
        let marker = CALLS_START;
        for step in 1..=marker.chars().count() {
            let (visible, _calls) = feed_in_steps(&format!("text\n{CALL}"), step);
            assert!(!visible.contains("DSML"), "step={step}: {visible:?}");
            assert!(!visible.contains('｜'), "step={step}: {visible:?}");
        }
    }

    #[test]
    fn text_around_the_call_survives() {
        let (visible, calls) = feed_in_steps(&format!("before\n{CALL}\nafter"), 5);
        assert_eq!(visible, "before\n\n\n\nafter");
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn a_message_without_markup_is_passed_through() {
        let mut stream = MessageStreamFilter::new();
        let text = "The paper reports a hazard ratio of 1.42.";
        assert_eq!(stream.feed(text), text);
        assert_eq!(stream.drain(), "");
        assert!(stream.take_calls().is_empty());
        assert!(!stream.saw_marker());
    }

    #[test]
    fn a_fenced_example_streams_as_text() {
        let text = format!("```\n{CALL}\n```");
        let total = text.chars().count();
        for step in [1usize, 2, 5, total] {
            let mut stream = MessageStreamFilter::new();
            let mut visible = String::new();
            let chars: Vec<char> = text.chars().collect();
            let mut index = 0usize;
            while index < chars.len() {
                let end = (index + step).min(chars.len());
                let chunk: String = chars[index..end].iter().collect();
                visible.push_str(&stream.feed(&chunk));
                index = end;
            }
            visible.push_str(&stream.drain());
            assert_eq!(visible, text, "step={step}");
            assert!(stream.take_calls().is_empty(), "step={step}");
        }
    }

    #[test]
    fn an_unterminated_call_is_parsed_at_the_end() {
        let mut stream = MessageStreamFilter::new();
        stream.feed(
            "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"Bash\">\n<｜｜DSML｜｜ parameter name=\"command\">ls</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>",
        );
        let visible = stream.drain();
        let calls = stream.take_calls();
        assert_eq!(visible, "");
        assert_eq!(calls[0]["name"], "Bash");
    }

    #[test]
    fn detects_a_call() {
        assert!(has_tool_calls(&format!("x{CALL}")));
    }

    #[test]
    fn a_plain_answer_has_none() {
        assert!(!has_tool_calls("the hazard ratio was 1.42"));
    }

    #[test]
    fn a_fenced_example_has_none() {
        let text = format!("```\n{CALL}\n```");
        assert!(has_tool_calls(&text));
        assert!(parse_tool_calls(&text).is_empty());
    }

    const LEAK: &str = "<thinking> </thinking>\n\n</｜｜DSML｜｜ calls>";

    #[test]
    fn a_dangling_closer_is_stripped() {
        assert_eq!(strip_tool_calls(LEAK), "<thinking> </thinking>\n\n");
    }

    #[test]
    fn a_dangling_closer_never_reaches_the_stream() {
        let chars: Vec<char> = LEAK.chars().collect();
        for step in 1..=chars.len() {
            let mut stream = MessageStreamFilter::new();
            let mut visible = String::new();
            let mut index = 0usize;
            while index < chars.len() {
                let end = (index + step).min(chars.len());
                let chunk: String = chars[index..end].iter().collect();
                visible.push_str(&stream.feed(&chunk));
                index = end;
            }
            visible.push_str(&stream.drain());
            assert_eq!(visible, "<thinking> </thinking>\n\n", "step={step}");
            assert!(stream.take_calls().is_empty(), "step={step}");
        }
    }

    #[test]
    fn a_dangling_invoke_and_parameter_closer_are_stripped_too() {
        let text = "answer\n</｜｜DSML｜｜ invoke></｜｜DSML｜｜ parameter>";
        assert_eq!(strip_tool_calls(text), "answer\n");
    }

    #[test]
    fn ordinary_angle_brackets_are_not_tags() {
        let text = "The HR was < 1 and p > 0.05, so <b>not</b> significant.";
        assert_eq!(strip_tool_calls(text), text);
        let mut stream = MessageStreamFilter::new();
        let mut visible = stream.feed(text);
        visible.push_str(&stream.drain());
        assert_eq!(visible, text);
    }

    #[test]
    fn a_markup_answer_becomes_a_tool_use_block() {
        let mut filter = MessageStreamFilter::new();
        let visible = filter.feed(CALL);
        let mut visible = visible;
        visible.push_str(&filter.drain());
        let calls = filter.take_calls();
        // The assembled non-streaming turn drops a whitespace-only text block
        // and reports the call; the streaming primitives produce exactly one
        // `tool_use` call with no DSML residue.
        assert!(visible.trim().is_empty());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["type"], "tool_use");
        assert_eq!(calls[0]["name"], "Bash");
        assert!(
            calls[0]["input"]["command"]
                .as_str()
                .unwrap()
                .contains("sed")
        );
        assert!(!serde_json::to_string(&calls).unwrap().contains("DSML"));
    }

    #[test]
    fn prose_around_the_call_survives() {
        let mut filter = MessageStreamFilter::new();
        let mut visible = filter.feed(&format!("Checking that.{CALL}"));
        visible.push_str(&filter.drain());
        let calls = filter.take_calls();
        assert_eq!(calls.len(), 1);
        assert!(visible.contains("Checking that."));
        assert_eq!(calls[0]["name"], "Bash");
    }

    #[test]
    fn a_whole_body_markup_answer_becomes_a_tool_use_block() {
        let mut message = json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": CALL}],
            "stop_reason": "end_turn",
        });
        assert!(lift_message_tool_calls(&mut message));
        assert_eq!(message["content"].as_array().unwrap().len(), 1);
        assert_eq!(message["content"][0]["type"], "tool_use");
        assert_eq!(message["content"][0]["name"], "Bash");
        assert_eq!(message["stop_reason"], "tool_use");
        assert!(!message.to_string().contains("DSML"));
    }

    #[test]
    fn a_whole_body_answer_keeps_its_prose_before_the_call() {
        let mut message = json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": format!("Checking that.{CALL}")}],
            "stop_reason": "end_turn",
        });
        assert!(lift_message_tool_calls(&mut message));
        let content = message["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert!(
            content[0]["text"]
                .as_str()
                .unwrap()
                .contains("Checking that.")
        );
        assert_eq!(content[1]["type"], "tool_use");
        assert_eq!(message["stop_reason"], "tool_use");
    }

    #[test]
    fn live_call_fixture_matches_the_documented_shape() {
        // Keep the two spellings in sync with the original test fixture.
        assert_eq!(CALL, LIVE_CALL);
        assert_eq!(CALL.matches("string=\"true\"").count(), 1);
        assert!(CALL.contains("<｜｜DSML｜｜ invoke"));
    }

    fn messages_event(payload: Value) -> Vec<u8> {
        crate::messages_web_search::sse_block(&payload)
    }

    fn parsed_events(frames: &[Vec<u8>]) -> Vec<Value> {
        frames
            .iter()
            .filter_map(|frame| crate::messages_web_search::event_json(frame))
            .collect()
    }

    #[test]
    fn a_messages_rewriter_drains_a_visible_tail_and_tracks_yields() {
        let mut rewriter = MessagesSseRewriter::new(Vec::new());
        let body = [
            json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[]}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"answer <"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ]
        .into_iter()
        .map(messages_event)
        .collect::<Vec<_>>()
        .concat();

        let mut frames = rewriter.feed(&body);
        frames.extend(rewriter.finish());
        let events = parsed_events(&frames);
        let text = events
            .iter()
            .filter(|event| {
                event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta"
            })
            .map(|event| event["delta"]["text"].as_str().unwrap_or_default())
            .collect::<String>();
        assert_eq!(text, "answer <");
        assert_eq!(rewriter.text_frames(), 1);
        assert_eq!(rewriter.drained_tail_chars(), 1);
        assert_eq!(rewriter.yielded()["content_block_delta"], 2);
    }

    #[test]
    fn a_messages_rewriter_finishes_an_unterminated_call() {
        let mut rewriter = MessagesSseRewriter::new(Vec::new());
        let body = [
            json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[]}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"Bash\"><｜｜DSML｜｜ parameter name=\"command\">ls</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke>"}}),
        ]
        .into_iter()
        .map(messages_event)
        .collect::<Vec<_>>()
        .concat();

        let mut frames = rewriter.feed(&body);
        frames.extend(rewriter.finish());
        let events = parsed_events(&frames);
        let tool = events
            .iter()
            .find(|event| {
                event["type"] == "content_block_start"
                    && event["content_block"]["type"] == "tool_use"
            })
            .expect("unterminated call should be synthesized");
        assert_eq!(tool["index"], 900);
        assert_eq!(tool["content_block"]["name"], "Bash");
        assert_eq!(rewriter.calls_parsed(), 1);
        assert_eq!(rewriter.drained_tail_chars(), 0);
    }
}
