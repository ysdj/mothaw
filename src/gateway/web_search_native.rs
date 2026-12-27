//! Raw tool-call text filters for Responses streams.
//!
//! Ports the parts of `young_router/proxy/web_search_native.py` that strip a
//! tool call the model printed as text -- a `<tool_call>` block or DeepSeek's
//! DSML markup (`<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} invoke name="exec">`) -- from every
//! visible text channel, then restore the parsed call as an output item. One
//! filter instance lives for a whole stream: the opening tag can arrive split
//! across deltas.

use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const DSML_MARKER: &str = "\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";
const RAW_TOOL_CALL_START: &str = "<tool_call>";

macro_rules! pattern {
    ($name:ident, $build:expr) => {
        fn $name() -> &'static Regex {
            static CELL: OnceLock<Regex> = OnceLock::new();
            CELL.get_or_init(|| Regex::new(&$build).expect("valid raw tool-call regex"))
        }
    };
}

pattern!(code_span_re, r"(?s)```.*?```|`[^`\n]*`".to_owned());
pattern!(
    raw_block_re,
    r"(?ims)^[ \t]*<tool_call>.*?</tool_call>".to_owned()
);
pattern!(raw_tail_re, r"(?ims)^[ \t]*<tool_call>.*$".to_owned());
pattern!(collapse_space_re, r"[ \t]+\n".to_owned());
pattern!(collapse_lines_re, r"\n{3,}".to_owned());
pattern!(
    web_search_citation_marker_re,
    r"\[\[\d+\]\]\(https?://".to_owned()
);
pattern!(web_search_action_kind_re, r"[\s_-]+".to_owned());
pattern!(web_search_url_re, r#"https?://[^\s<>"]+"#.to_owned());
pattern!(web_search_primary_suffix_re, r"-(\d+)$".to_owned());

pattern!(
    dsml_calls_block_re,
    format!("(?is)<{m}\\s*calls>.*?</{m}\\s*calls>", m = DSML_MARKER)
);
pattern!(
    dsml_calls_tail_re,
    format!("(?is)<{m}\\s*calls>.*\\z", m = DSML_MARKER)
);
pattern!(
    dsml_invoke_block_re,
    format!(
        "(?is)<{m}\\s*invoke\\b[^>]*>.*?</{m}\\s*invoke\\s*>",
        m = DSML_MARKER
    )
);
pattern!(
    dsml_invoke_tail_re,
    format!("(?is)<{m}\\s*invoke\\b[^>]*>.*\\z", m = DSML_MARKER)
);
pattern!(
    dsml_parameter_block_re,
    format!(
        "(?is)<{m}\\s*parameter\\b[^>]*>.*?</{m}\\s*parameter\\s*>",
        m = DSML_MARKER
    )
);
pattern!(
    dsml_parameter_tail_re,
    format!("(?is)<{m}\\s*parameter\\b[^>]*>.*\\z", m = DSML_MARKER)
);
pattern!(
    dsml_any_tag_re,
    format!(
        "(?is)</?{m}\\s*(?:calls|invoke|parameter)\\b[^>]*>",
        m = DSML_MARKER
    )
);
pattern!(
    dsml_partial_tail_re,
    format!("(?is)<{m}[^>\\n]*\\z", m = DSML_MARKER)
);

pattern!(
    dsml_tag_start_re,
    format!("^<(/)?{m}\\s*(calls|invoke|parameter)\\b", m = DSML_MARKER)
);
pattern!(
    dsml_open_tag_re,
    format!(
        "(?i)<{m}\\s*(calls|invoke|parameter)\\b([^>]*)>",
        m = DSML_MARKER
    )
);
pattern!(
    dsml_invoke_close_re,
    format!("(?i)</{m}\\s*invoke\\s*>", m = DSML_MARKER)
);
pattern!(
    dsml_calls_close_re,
    format!("(?i)</{m}\\s*calls\\s*>", m = DSML_MARKER)
);
pattern!(
    dsml_parameter_close_re,
    format!("(?i)</{m}\\s*parameter\\s*>", m = DSML_MARKER)
);
pattern!(
    dsml_parameter_re,
    format!(
        "(?is)<{m}\\s*parameter\\s+name=\"([^\"]+)\"(\\s+[^>]*)?>(.*?)</{m}\\s*parameter\\s*>",
        m = DSML_MARKER
    )
);
pattern!(name_attribute_re, r#"\bname="([^"]+)""#.to_owned());
pattern!(string_false_re, r#"\bstring="false""#.to_owned());
pattern!(raw_close_re, r"(?i)</tool_call>".to_owned());

fn close_regex(marker: MarkerKind) -> &'static Regex {
    match marker {
        MarkerKind::Raw => raw_close_re(),
        MarkerKind::Calls => dsml_calls_close_re(),
        MarkerKind::Invoke => dsml_invoke_close_re(),
        MarkerKind::Parameter => dsml_parameter_close_re(),
    }
}

/// A code span or fence in the text: content, not wire protocol.
fn code_segments(text: &str) -> Vec<(usize, usize)> {
    code_span_re()
        .find_iter(text)
        .map(|m| (m.start(), m.end()))
        .collect()
}

fn plain_segments(text: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut last = 0usize;
    for (start, end) in code_segments(text) {
        segments.push(text[last..start].to_owned());
        last = end;
    }
    segments.push(text[last..].to_owned());
    segments
}

fn clean_segment(segment: &str) -> String {
    let mut cleaned = raw_block_re().replace_all(segment, "").into_owned();
    cleaned = raw_tail_re().replace_all(&cleaned, "").into_owned();
    cleaned = dsml_calls_block_re().replace_all(&cleaned, "").into_owned();
    cleaned = dsml_calls_tail_re().replace_all(&cleaned, "").into_owned();
    // The live leak carried no `calls` wrapper and no closing `invoke`:
    // `<invoke name="exec">` followed by its parameters.
    cleaned = dsml_invoke_block_re()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = dsml_invoke_tail_re().replace_all(&cleaned, "").into_owned();
    cleaned = dsml_parameter_block_re()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = dsml_parameter_tail_re()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = dsml_any_tag_re().replace_all(&cleaned, "").into_owned();
    cleaned = dsml_partial_tail_re()
        .replace_all(&cleaned, "")
        .into_owned();
    if cleaned != segment && is_orphan_period(&cleaned) {
        cleaned.clear();
    }
    cleaned
}

fn is_orphan_period(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed == "." || trimmed == "。"
}

/// Remove raw tool-call blocks and DSML markup from text a client renders.
///
/// Fenced examples are content, not calls, so they are left alone.
pub(super) fn strip_raw_tool_call_blocks(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut last = 0usize;
    for (start, end) in code_segments(text) {
        cleaned.push_str(&clean_segment(&text[last..start]));
        cleaned.push_str(&text[start..end]);
        last = end;
    }
    cleaned.push_str(&clean_segment(&text[last..]));
    if cleaned == text {
        return text.to_owned();
    }
    let cleaned = collapse_space_re().replace_all(&cleaned, "\n").into_owned();
    collapse_lines_re()
        .replace_all(&cleaned, "\n\n")
        .into_owned()
}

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

/// The model writes its arguments HTML-escaped; decode the named and numeric
/// entities the wire actually carries.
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

fn identifier() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default()
}

/// Every DSML invoke the text carries, as `function_call` items.
///
/// A `calls` wrapper is not required and an unterminated invoke is still the
/// call the model wrote: its closed parameters are all there is.
#[allow(dead_code)]
pub(super) fn raw_dsml_tool_call_items(text: &str) -> Vec<Value> {
    let mut items = Vec::new();
    for segment in plain_segments(text) {
        let mut openers: Vec<(usize, usize, String)> = Vec::new();
        for captures in dsml_open_tag_re().captures_iter(&segment) {
            if !captures
                .get(1)
                .is_some_and(|name| name.as_str().eq_ignore_ascii_case("invoke"))
            {
                continue;
            }
            let Some(whole) = captures.get(0) else {
                continue;
            };
            openers.push((
                whole.start(),
                whole.end(),
                captures
                    .get(2)
                    .map(|attributes| attributes.as_str().to_owned())
                    .unwrap_or_default(),
            ));
        }
        let mut consumed_until = 0usize;
        for position in 0..openers.len() {
            let (start, body_start, attributes) = openers[position].clone();
            if start < consumed_until {
                continue;
            }
            let Some(name) = name_attribute_re()
                .captures(&attributes)
                .and_then(|captures| captures.get(1))
                .map(|name| html_unescape(name.as_str()).trim().to_owned())
            else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let next_start = openers
                .get(position + 1)
                .map(|opener| opener.0)
                .unwrap_or(segment.len());
            let close = dsml_invoke_close_re()
                .find(&segment[body_start..])
                .map(|close| (body_start + close.start(), body_start + close.end()));
            let closed = close.is_some_and(|(start, _)| start < next_start);
            let (body, consumed) = match (closed, close) {
                (true, Some((start, end))) => (&segment[body_start..start], end),
                _ => (&segment[body_start..next_start], next_start),
            };
            consumed_until = consumed;
            let mut arguments = Map::new();
            for parameter in dsml_parameter_re().captures_iter(body) {
                let Some(key) = parameter.get(1) else {
                    continue;
                };
                let key = html_unescape(key.as_str()).trim().to_owned();
                let value = html_unescape(parameter.get(3).map(|text| text.as_str()).unwrap_or(""));
                let attributes = parameter.get(2).map(|attr| attr.as_str()).unwrap_or("");
                let value = if string_false_re().is_match(attributes) {
                    // The body is the model's own text; one that is not JSON
                    // after all stays the string it is.
                    serde_json::from_str::<Value>(&value).unwrap_or(Value::String(value))
                } else {
                    Value::String(value)
                };
                arguments.insert(key, value);
            }
            if !closed && arguments.is_empty() {
                // A bare opening tag with nothing in it is not a call.
                continue;
            }
            let call_id = format!("dsml_call_{}_{}", identifier(), items.len());
            items.push(json!({
                "id": call_id,
                "call_id": call_id,
                "type": "function_call",
                "name": name,
                "arguments": Value::Object(arguments).to_string(),
                "status": "completed",
            }));
        }
    }
    items
}

fn tag_prefix() -> String {
    format!("<{DSML_MARKER}")
}

fn close_prefix() -> String {
    format!("</{DSML_MARKER}")
}

/// How much of `text`'s tail could still grow into a DSML tag.
fn dsml_partial_tag_len(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let lowered = text.to_ascii_lowercase();
    let bytes = lowered.as_bytes();
    let markers = [
        tag_prefix().to_ascii_lowercase(),
        close_prefix().to_ascii_lowercase(),
    ];
    let mut keep = 0usize;
    for marker in &markers {
        let marker = marker.as_bytes();
        let max = bytes.len().min(marker.len());
        for length in (1..=max).rev() {
            if marker.starts_with(&bytes[bytes.len() - length..]) {
                keep = keep.max(length);
                break;
            }
        }
    }
    if keep > 0 {
        return keep;
    }
    for marker in &markers {
        let Some(start) = lowered.rfind(marker.as_str()) else {
            continue;
        };
        let rest = &lowered[start + marker.len()..];
        if rest.contains('>') || rest.contains('\n') {
            continue;
        }
        let name = rest.trim().trim_start_matches('/');
        if name.is_empty()
            || ["calls", "invoke", "parameter"]
                .iter()
                .any(|candidate| candidate.starts_with(name) || name.starts_with(candidate))
        {
            return lowered.len() - start;
        }
    }
    0
}

fn pending_prefix_len(text: &str, marker: &str) -> usize {
    let text = text.to_ascii_lowercase();
    let marker = marker.to_ascii_lowercase();
    let text = text.as_bytes();
    let marker = marker.as_bytes();
    let max = text.len().min(marker.len().saturating_sub(1));
    for length in (1..=max).rev() {
        if marker.starts_with(&text[text.len() - length..]) {
            return length;
        }
    }
    0
}

fn advance_delimiter(delimiter: &str, text: &str) -> String {
    let mut current = delimiter.to_owned();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index] == b'`' {
            index += 1;
        }
        let run = &text[start..index];
        if current.is_empty() {
            current = run.to_owned();
        } else if current == run {
            current.clear();
        }
    }
    current
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerKind {
    Raw,
    Calls,
    Invoke,
    Parameter,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventAction {
    Open,
    Drop,
    Pending,
}

#[derive(Clone, Copy)]
struct Event {
    index: usize,
    action: EventAction,
    kind: MarkerKind,
    end: usize,
}

/// Streaming filter for one Responses message channel.
///
/// It holds a possible opening tag until it is complete, drops the whole
/// block from the visible text, and keeps the parsed calls for the terminal
/// event.
pub(super) struct RawToolCallTextFilter {
    collect_tool_calls: bool,
    buffer: String,
    end_marker: Option<MarkerKind>,
    line_prefix: String,
    code_delimiter: String,
    hidden_block_parts: Vec<String>,
    raw_tool_call_items: Vec<Value>,
    reasoning_filters: HashMap<String, RawToolCallTextFilter>,
}

impl RawToolCallTextFilter {
    pub(super) fn new() -> Self {
        Self {
            collect_tool_calls: true,
            buffer: String::new(),
            end_marker: None,
            line_prefix: String::new(),
            code_delimiter: String::new(),
            hidden_block_parts: Vec::new(),
            raw_tool_call_items: Vec::new(),
            reasoning_filters: HashMap::new(),
        }
    }

    fn reasoning() -> Self {
        let mut filter = Self::new();
        filter.collect_tool_calls = false;
        filter
    }

    fn segment_reset(&mut self) {
        self.buffer.clear();
        self.end_marker = None;
        self.line_prefix.clear();
        self.code_delimiter.clear();
        self.hidden_block_parts.clear();
    }

    fn held(&self) -> String {
        let mut held = self.hidden_block_parts.concat();
        held.push_str(&self.buffer);
        held
    }

    /// Some Responses-compatible providers emit the tool block in text deltas
    /// but omit that text from `response.completed`; keep the parsed call
    /// until that terminal event so the tool protocol survives.
    pub(super) fn finish_message(&mut self, text: Option<&str>) {
        if self.collect_tool_calls {
            let held = self.held();
            if !held.is_empty() {
                let items = raw_dsml_tool_call_items(&held);
                self.raw_tool_call_items.extend(items);
            }
            if self.raw_tool_call_items.is_empty()
                && let Some(text) = text
            {
                let items = raw_dsml_tool_call_items(text);
                self.raw_tool_call_items.extend(items);
            }
        }
        self.segment_reset();
    }

    pub(super) fn take_raw_tool_call_items(&mut self) -> Vec<Value> {
        if self.collect_tool_calls {
            let held = self.held();
            if !held.is_empty() {
                let items = raw_dsml_tool_call_items(&held);
                self.raw_tool_call_items.extend(items);
            }
        }
        let items = std::mem::take(&mut self.raw_tool_call_items);
        self.segment_reset();
        items
    }

    fn reasoning_filter(&mut self, key: &str) -> &mut RawToolCallTextFilter {
        self.reasoning_filters
            .entry(key.to_owned())
            .or_insert_with(Self::reasoning)
    }

    fn visible(&mut self, text: &str) -> String {
        self.code_delimiter = advance_delimiter(&self.code_delimiter, text);
        let mut combined = String::with_capacity(self.line_prefix.len() + text.len());
        combined.push_str(&self.line_prefix);
        combined.push_str(text);
        self.line_prefix = combined.rsplit('\n').next().unwrap_or_default().to_owned();
        text.to_owned()
    }

    fn can_start(&self, prefix: &str) -> bool {
        if !advance_delimiter(&self.code_delimiter, prefix).is_empty() {
            return false;
        }
        let mut combined = String::with_capacity(self.line_prefix.len() + prefix.len());
        combined.push_str(&self.line_prefix);
        combined.push_str(prefix);
        combined
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .trim()
            .is_empty()
    }

    fn delimiter_after(&self, text: &str) -> String {
        advance_delimiter(&self.code_delimiter, text)
    }

    /// The first raw tool-call token in the buffer outside code spans.
    fn next_event(&self) -> Option<Event> {
        let buffer = self.buffer.as_str();
        let lowered = buffer.to_ascii_lowercase();
        let mut search_from = 0usize;
        while let Some(offset) = lowered[search_from..].find('<') {
            let index = search_from + offset;
            search_from = index + 1;
            let prefix = &buffer[..index];
            if !self.delimiter_after(prefix).is_empty() {
                continue;
            }
            if lowered[index..].starts_with(RAW_TOOL_CALL_START) {
                if self.can_start(prefix) {
                    return Some(Event {
                        index,
                        action: EventAction::Open,
                        kind: MarkerKind::Raw,
                        end: index + RAW_TOOL_CALL_START.len(),
                    });
                }
                continue;
            }
            if let Some(captures) = dsml_tag_start_re().captures(&buffer[index..]) {
                let closing = captures.get(1).is_some();
                let kind = match captures
                    .get(2)
                    .map(|name| name.as_str().to_ascii_lowercase())
                    .unwrap_or_default()
                    .as_str()
                {
                    "calls" => MarkerKind::Calls,
                    "invoke" => MarkerKind::Invoke,
                    _ => MarkerKind::Parameter,
                };
                let matched_end = captures.get(0).map(|whole| whole.end()).unwrap_or(0);
                let search_start = index + matched_end;
                let Some(offset) = buffer[search_start..].find('>') else {
                    return Some(Event {
                        index,
                        action: EventAction::Pending,
                        kind,
                        end: buffer.len(),
                    });
                };
                return Some(Event {
                    index,
                    action: if closing {
                        EventAction::Drop
                    } else {
                        EventAction::Open
                    },
                    kind,
                    end: search_start + offset + 1,
                });
            }
            if dsml_partial_tag_len(&buffer[index..]) > 0 {
                return Some(Event {
                    index,
                    action: EventAction::Pending,
                    kind: MarkerKind::Parameter,
                    end: buffer.len(),
                });
            }
        }
        None
    }

    pub(super) fn consume(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        self.buffer.push_str(text);
        let mut output = String::new();
        while !self.buffer.is_empty() {
            if let Some(marker) = self.end_marker {
                let mut combined = self.hidden_block_parts.concat();
                combined.push_str(&self.buffer);
                let Some(close) = close_regex(marker).find(&combined) else {
                    self.hidden_block_parts
                        .push(std::mem::take(&mut self.buffer));
                    break;
                };
                let block = combined[..close.end()].to_owned();
                if self.collect_tool_calls && marker != MarkerKind::Parameter {
                    let items = raw_dsml_tool_call_items(&block);
                    self.raw_tool_call_items.extend(items);
                }
                self.hidden_block_parts.clear();
                self.buffer = combined[close.end()..].to_owned();
                self.end_marker = None;
                continue;
            }
            if let Some(event) = self.next_event() {
                let prefix = self.buffer[..event.index].to_owned();
                if !is_orphan_period(&prefix) {
                    let visible = self.visible(&prefix);
                    output.push_str(&visible);
                }
                match event.action {
                    EventAction::Pending => {
                        self.buffer = self.buffer[event.index..].to_owned();
                        break;
                    }
                    EventAction::Drop => {
                        self.buffer = self.buffer[event.end..].to_owned();
                        continue;
                    }
                    EventAction::Open => {
                        self.buffer = self.buffer[event.index..].to_owned();
                        self.hidden_block_parts.clear();
                        self.end_marker = Some(event.kind);
                        continue;
                    }
                }
            }
            let mut raw_keep = pending_prefix_len(&self.buffer, RAW_TOOL_CALL_START);
            if raw_keep > 0 && !self.can_start(&self.buffer[..self.buffer.len() - raw_keep]) {
                raw_keep = 0;
            }
            let keep = raw_keep.max(dsml_partial_tag_len(&self.buffer));
            if keep > 0 {
                let split = self.buffer.len() - keep;
                let prefix = self.buffer[..split].to_owned();
                if !is_orphan_period(&prefix) {
                    let visible = self.visible(&prefix);
                    output.push_str(&visible);
                }
                self.buffer = self.buffer[split..].to_owned();
                break;
            }
            if self.line_prefix.trim().is_empty() && is_orphan_period(&self.buffer) {
                break;
            }
            let rest = std::mem::take(&mut self.buffer);
            let visible = self.visible(&rest);
            output.push_str(&visible);
        }
        output
    }
}

/// What a sanitizer did to one outbound frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChunkOutcome {
    /// The frame is wire protocol with nothing left to show.
    Drop,
    Unchanged,
    Changed,
}

fn reasoning_key(kind: &str, value: &Value) -> String {
    let prefix = kind.rsplit_once('.').map(|(head, _)| head).unwrap_or(kind);
    format!("{prefix}:{}", value["item_id"].as_str().unwrap_or("None"))
}

fn sanitize_text_part(part: &mut Value) -> bool {
    let Some(text) = part["text"].as_str().map(str::to_owned) else {
        return false;
    };
    let cleaned = strip_raw_tool_call_blocks(&text);
    if cleaned == text {
        return false;
    }
    part["text"] = cleaned.into();
    true
}

fn sanitize_message_item(item: &mut Value) -> bool {
    if item["type"] != "message" {
        return false;
    }
    let Some(content) = item["content"].as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for part in content.iter_mut() {
        if part["type"] == "output_text" && sanitize_text_part(part) {
            changed = true;
        }
    }
    changed
}

fn sanitize_reasoning_item(item: &mut Value) -> bool {
    if item["type"] != "reasoning" {
        return false;
    }
    let mut changed = false;
    for field in ["summary", "content"] {
        let Some(parts) = item[field].as_array_mut() else {
            continue;
        };
        for part in parts.iter_mut() {
            if matches!(
                part["type"].as_str(),
                Some("summary_text" | "reasoning_text" | "text")
            ) && sanitize_text_part(part)
            {
                changed = true;
            }
        }
    }
    changed
}

fn message_text(item: &Value) -> String {
    if let Some(text) = item["content"].as_str() {
        return text.to_owned();
    }
    let Some(parts) = item["content"].as_array() else {
        return String::new();
    };
    let mut texts = Vec::new();
    for part in parts {
        let text = part["text"]
            .as_str()
            .filter(|text| !text.is_empty())
            .or_else(|| part["output_text"].as_str().filter(|text| !text.is_empty()));
        if let Some(text) = text {
            texts.push(text);
        }
    }
    texts.join("\n")
}

fn response_text(response: &Value) -> String {
    let mut texts = Vec::new();
    if let Some(text) = response["output_text"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        texts.push(text.to_owned());
    }
    if let Some(output) = response["output"].as_array() {
        for item in output {
            if item["type"] == "message" {
                texts.push(message_text(item));
            }
        }
    }
    texts.join("\n")
}

fn drop_empty_output_text(response: &mut Value) {
    if response_text(response).trim().is_empty()
        && let Some(response) = response.as_object_mut()
    {
        response.remove("output_text");
    }
}

fn web_search_value_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn web_search_process_id() -> u32 {
    std::process::id()
}

fn web_search_now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn web_search_clean_url_str(value: &str) -> Option<String> {
    let mut url = value
        .trim()
        .trim_end_matches(&['.', ',', ';', ':', ']', '}'][..])
        .to_owned();
    if let Some(marker) = web_search_citation_marker_re().find(&url) {
        url.truncate(marker.start());
        url = url
            .trim_end_matches(&['.', ',', ';', ':', ']', '}'][..])
            .to_owned();
    }
    while url.ends_with(')') && url.matches(')').count() > url.matches('(').count() {
        url.pop();
        url = url
            .trim_end_matches(&['.', ',', ';', ':', ']', '}'][..])
            .to_owned();
    }
    (url.starts_with("http://") || url.starts_with("https://")).then_some(url)
}

fn web_search_clean_url(value: &Value) -> Option<String> {
    web_search_clean_url_str(value.as_str()?)
}

fn web_search_page_number(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if value.is_boolean() {
        return None;
    }
    if let Some(page) = value.as_i64() {
        return (page >= 1).then_some(page);
    }
    let text = value.as_str()?.trim();
    if text.is_empty() || !text.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok().filter(|page| *page >= 1)
}

fn web_search_looks_like_tool_json_fragment(text: &str) -> bool {
    let stripped = text.trim();
    if !(stripped.starts_with('{') || stripped.starts_with('[')) {
        return false;
    }
    let lowered = stripped.to_ascii_lowercase();
    if ![
        "\"url\"",
        "'url'",
        "\"query\"",
        "'query'",
        "\"pattern\"",
        "'pattern'",
        "\"action\"",
        "'action'",
        "openpage",
        "findinpage",
    ]
    .iter()
    .any(|marker| lowered.contains(marker))
    {
        return false;
    }
    serde_json::from_str::<Value>(stripped).is_err()
}

fn web_search_action_label(action: &Value) -> String {
    match action.get("type").and_then(Value::as_str) {
        Some("openPage") => action
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        Some("findInPage") => {
            let pattern = action.get("pattern").and_then(Value::as_str).unwrap_or("");
            let url = action.get("url").and_then(Value::as_str).unwrap_or("");
            if !pattern.is_empty() && !url.is_empty() {
                format!("{pattern} in {url}")
            } else if !url.is_empty() {
                url.to_owned()
            } else {
                pattern.to_owned()
            }
        }
        _ => {
            let query = action.get("query").and_then(Value::as_str).unwrap_or("");
            let page = web_search_page_number(action.get("page")).unwrap_or(1);
            if !query.is_empty() && page > 1 {
                format!("{query} (page {page})")
            } else {
                query.to_owned()
            }
        }
    }
}

fn web_search_call_action_kind(value: &Value) -> Option<&'static str> {
    let source = value.as_str()?;
    let normalized = web_search_action_kind_re()
        .replace_all(&source.trim().to_ascii_lowercase(), "")
        .into_owned();
    match normalized.as_str() {
        "search" | "query" | "websearch" => Some("search"),
        "open" | "openpage" | "page" | "openurl" | "read" | "readpage" => Some("openPage"),
        "find" | "findinpage" | "findonpage" | "searchinpage" => Some("findInPage"),
        _ => None,
    }
}

fn web_search_nonempty_strings(value: &Value) -> Vec<String> {
    let mut strings = Vec::new();
    match value {
        Value::String(text) => {
            let text = text.trim();
            if !text.is_empty() {
                strings.push(text.to_owned());
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    let text = text.trim();
                    if !text.is_empty() && !strings.iter().any(|existing| existing == text) {
                        strings.push(text.to_owned());
                    }
                }
            }
        }
        _ => {}
    }
    strings
}

fn web_search_source_urls_from_action(action: &Value) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    let mut add = |value: &Value| {
        if let Some(url) = web_search_clean_url(value)
            && !urls.iter().any(|existing| existing == &url)
        {
            urls.push(url);
        }
    };
    if let Some(sources) = action.get("sources").and_then(Value::as_array) {
        for source in sources {
            if source.is_object() {
                if let Some(value) = source.get("url") {
                    add(value);
                }
            } else {
                add(source);
            }
        }
    }
    urls
}

fn web_search_apply_source_urls(action: &mut Value, source_urls: &[String]) {
    let mut clean_urls: Vec<String> = Vec::new();
    let mut candidates = web_search_source_urls_from_action(action);
    candidates.extend(source_urls.iter().cloned());
    for url in candidates {
        if let Some(clean) = web_search_clean_url_str(&url)
            && !clean_urls.iter().any(|existing| existing == &clean)
        {
            clean_urls.push(clean);
        }
    }
    if !clean_urls.is_empty() && action.is_object() {
        clean_urls.truncate(20);
        action["sources"] = Value::Array(
            clean_urls
                .iter()
                .map(|url| json!({"type": "url", "url": url}))
                .collect(),
        );
    }
}

fn web_search_sanitize_call_item(item: &Value, source_urls: &[String]) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("web_search_call") {
        return Some(item.clone());
    }
    let action = item
        .get("action")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let lookup_action = action
        .get("bridge_action")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| action.clone());

    let mut query_candidates: Vec<String> = Vec::new();
    for candidate in [
        action.get("query"),
        action.get("queries"),
        lookup_action.get("query"),
        lookup_action.get("queries"),
        item.get("query"),
    ] {
        if let Some(candidate) = candidate {
            for query in web_search_nonempty_strings(candidate) {
                if !query_candidates.contains(&query) {
                    query_candidates.push(query);
                }
            }
        }
    }
    let unique_queries = query_candidates;

    let action_kind = web_search_call_action_kind(
        lookup_action
            .get("type")
            .filter(|value| web_search_value_is_truthy(value))
            .or_else(|| {
                action
                    .get("type")
                    .filter(|value| web_search_value_is_truthy(value))
            })
            .unwrap_or(&Value::Null),
    );
    let url_choice = [
        lookup_action.get("url"),
        lookup_action.get("href"),
        lookup_action.get("page_url"),
        action.get("url"),
        action.get("href"),
        action.get("page_url"),
    ]
    .into_iter()
    .flatten()
    .find(|value| web_search_value_is_truthy(value));
    let url = match url_choice {
        Some(choice) => web_search_clean_url(choice),
        None => unique_queries
            .first()
            .and_then(|query| web_search_clean_url_str(query)),
    };
    let pattern_choice = [
        lookup_action.get("pattern"),
        lookup_action.get("text"),
        lookup_action.get("needle"),
        action.get("pattern"),
        action.get("text"),
        action.get("needle"),
    ]
    .into_iter()
    .flatten()
    .find(|value| web_search_value_is_truthy(value));
    let pattern = pattern_choice
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    let page_choice = [lookup_action.get("page"), action.get("page")]
        .into_iter()
        .flatten()
        .find(|value| web_search_value_is_truthy(value));
    let page = web_search_page_number(page_choice);

    let mut action_kind = action_kind;
    if action_kind.is_none() {
        if url.is_some() && pattern.is_some() {
            action_kind = Some("findInPage");
        } else if url.is_some() && unique_queries.is_empty() {
            action_kind = Some("openPage");
        } else if !unique_queries.is_empty() {
            action_kind = Some("search");
        }
    }

    let original_source_urls = web_search_source_urls_from_action(&action);
    let mut clean_action = Map::new();
    let label: String;
    match action_kind {
        Some("search") => {
            if unique_queries.is_empty() {
                return None;
            }
            let mut label_action = json!({"type": "search", "query": unique_queries[0]});
            if page.is_some_and(|page| page > 1) {
                label_action["page"] = json!(page.unwrap().to_string());
            }
            label = web_search_action_label(&label_action);
            if web_search_looks_like_tool_json_fragment(&label) {
                return None;
            }
            clean_action.insert("type".into(), json!("search"));
            clean_action.insert("query".into(), json!(unique_queries[0]));
            if page.is_some_and(|page| page > 1) {
                clean_action.insert("page".into(), json!(page.unwrap().to_string()));
            }
            if unique_queries.len() > 1 {
                clean_action.insert("queries".into(), json!(unique_queries));
            }
        }
        Some("openPage") => {
            if let Some(url) = url.as_deref() {
                let label_action = json!({"type": "openPage", "url": url});
                label = web_search_action_label(&label_action);
                clean_action.insert("type".into(), json!("search"));
                clean_action.insert("query".into(), json!(label));
            } else {
                if unique_queries.is_empty() {
                    return None;
                }
                label = unique_queries[0].clone();
                clean_action.insert("type".into(), json!("search"));
                clean_action.insert("query".into(), json!(label));
            }
        }
        Some("findInPage") => {
            if let Some(url) = url.as_deref() {
                let mut pattern = pattern;
                if pattern.is_none() && !unique_queries.is_empty() {
                    pattern = Some(unique_queries[0].clone());
                }
                let pattern = pattern?;
                let label_action = json!({
                    "type": "findInPage",
                    "url": url,
                    "pattern": pattern.trim(),
                });
                label = web_search_action_label(&label_action);
                clean_action.insert("type".into(), json!("search"));
                clean_action.insert("query".into(), json!(label));
            } else {
                if unique_queries.is_empty() {
                    return None;
                }
                label = unique_queries[0].clone();
                clean_action.insert("type".into(), json!("search"));
                clean_action.insert("query".into(), json!(label));
            }
        }
        _ => return None,
    }
    if label.trim().is_empty()
        || !clean_action
            .get("query")
            .and_then(Value::as_str)
            .is_some_and(|query| !query.trim().is_empty())
    {
        return None;
    }

    let mut merged_source_urls = original_source_urls;
    merged_source_urls.extend(source_urls.iter().cloned());
    let mut clean_action_value = Value::Object(clean_action);
    web_search_apply_source_urls(&mut clean_action_value, &merged_source_urls);
    let mut clean_item = item.clone();
    if let Some(clean_item) = clean_item.as_object_mut() {
        clean_item.insert("type".into(), json!("web_search_call"));
        let status = clean_item
            .get("status")
            .and_then(Value::as_str)
            .filter(|status| !status.is_empty())
            .unwrap_or("completed")
            .to_owned();
        clean_item.insert("status".into(), json!(status));
        clean_item.insert("query".into(), json!(label));
        clean_item.insert("action".into(), clean_action_value);
        if clean_item
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            clean_item.insert(
                "id".into(),
                json!(format!(
                    "ws_sanitized_{}_{}",
                    web_search_process_id(),
                    web_search_now_ns()
                )),
            );
        }
    }
    Some(clean_item)
}

fn web_search_external_call_item_for_action(
    action: &Value,
    source_urls: &[String],
) -> Option<Value> {
    let mut clean_action = action.clone();
    let action_type = clean_action
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if action_type == "openPage" || action_type == "findInPage" {
        let label_action = json!({
            "type": action_type,
            "url": clean_action.get("url").and_then(Value::as_str).unwrap_or(""),
            "pattern": clean_action.get("pattern").and_then(Value::as_str).unwrap_or(""),
        });
        clean_action["query"] = json!(web_search_action_label(&label_action));
        clean_action["type"] = json!("search");
    }
    let item = json!({
        "id": format!("ws_bridge_{}_{}", web_search_process_id(), web_search_now_ns()),
        "type": "web_search_call",
        "status": "completed",
        "action": clean_action,
    });
    web_search_sanitize_call_item(&item, source_urls)
}

const PROVIDER_HOSTED_WEB_SEARCH_TYPES: [&str; 3] = [
    "openrouter:web_search",
    "openrouter.web_search",
    "openrouter_web_search",
];

fn web_search_provider_hosted_type(value: &Value) -> Option<String> {
    let normalized = value.as_str()?.trim().to_ascii_lowercase();
    PROVIDER_HOSTED_WEB_SEARCH_TYPES
        .contains(&normalized.as_str())
        .then_some(normalized)
}

fn web_search_is_provider_hosted_item(item: &Value) -> bool {
    item.is_object()
        && item
            .get("type")
            .and_then(web_search_provider_hosted_type)
            .is_some()
}

fn web_search_hidden_reasoning_item_id(item_id: &Value) -> bool {
    item_id
        .as_str()
        .is_some_and(|item_id| item_id.starts_with("tco_"))
}

fn web_search_hidden_reasoning_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("reasoning")
        && item
            .get("id")
            .is_some_and(web_search_hidden_reasoning_item_id)
}

fn web_search_hidden_primary_reasoning_item(item: &Value) -> bool {
    if !web_search_hidden_reasoning_item(item) {
        return false;
    }
    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
    match web_search_primary_suffix_re().captures(item_id) {
        Some(captures) => captures.get(1).is_some_and(|index| index.as_str() == "0"),
        None => true,
    }
}

pub(super) fn request_has_web_search_tool(request: &Value) -> bool {
    request
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool.as_object().is_some_and(|tool| {
                    matches!(
                        tool.get("type").and_then(Value::as_str),
                        Some(
                            "web_search"
                                | "web_search_preview"
                                | "openrouter:web_search"
                                | "openrouter.web_search"
                                | "openrouter_web_search"
                        )
                    )
                })
            })
        })
}

fn web_search_hidden_call_item(
    item: &Value,
    request: Option<&Value>,
    source_urls: &[String],
    status: &str,
) -> Option<Value> {
    if !request.is_some_and(request_has_web_search_tool)
        || !web_search_hidden_primary_reasoning_item(item)
    {
        return None;
    }
    let item_id = item.get("id")?.as_str()?;
    let mut search_item = web_search_external_call_item_for_action(
        &json!({"type": "search", "query": "Web search"}),
        source_urls,
    )?;
    search_item["id"] = json!(format!("ws_{item_id}"));
    search_item["status"] = json!(status);
    Some(search_item)
}

fn web_search_final_answer_message_item(item: &Value) -> Value {
    if !item.is_object()
        || item.get("type").and_then(Value::as_str) != Some("message")
        || item.get("role").and_then(Value::as_str) != Some("assistant")
        || item.get("phase").is_some_and(|phase| !phase.is_null())
    {
        return item.clone();
    }
    let mut clean = item.clone();
    clean["phase"] = json!("final_answer");
    clean
}

fn web_search_decode_tool_arguments(value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };
    let text = text.trim();
    if text.is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(text).unwrap_or_else(|_| value.clone())
}

fn web_search_collect_query_strings(value: &Value, queries: &mut Vec<String>, depth: usize) {
    if value.is_null() || depth > 6 || queries.len() >= 10 {
        return;
    }
    let decoded = web_search_decode_tool_arguments(value);
    if let Some(items) = decoded.as_array() {
        for child in items {
            web_search_collect_query_strings(child, queries, depth + 1);
            if queries.len() >= 10 {
                return;
            }
        }
        return;
    }
    let Some(object) = decoded.as_object() else {
        return;
    };
    for (key, child) in object {
        let normalized = key.trim().to_ascii_lowercase();
        if ["query", "queries", "q", "search_query", "search_queries"]
            .contains(&normalized.as_str())
        {
            for query in web_search_nonempty_strings(child) {
                if web_search_clean_url_str(&query).is_some()
                    || web_search_looks_like_tool_json_fragment(&query)
                {
                    continue;
                }
                if !queries.contains(&query) {
                    queries.push(query);
                }
            }
        }
    }
    for child in object.values() {
        if child.is_object() || child.is_array() || child.is_string() {
            web_search_collect_query_strings(child, queries, depth + 1);
            if queries.len() >= 10 {
                return;
            }
        }
    }
}

fn web_search_provider_hosted_query_strings(item: &Value) -> Vec<String> {
    let mut queries = Vec::new();
    web_search_collect_query_strings(item, &mut queries, 0);
    queries
}

fn web_search_add_source_url(urls: &mut Vec<String>, candidate: &Value) {
    if let Some(url) = web_search_clean_url(candidate)
        && !urls.iter().any(|existing| existing == &url)
    {
        urls.push(url);
    }
}

fn web_search_collect_source_urls(value: &Value, urls: &mut Vec<String>, depth: usize) {
    if value.is_null() || depth > 8 || urls.len() >= 20 {
        return;
    }
    if let Some(text) = value.as_str() {
        for found in web_search_url_re().find_iter(text) {
            web_search_add_source_url(urls, &json!(found.as_str()));
            if urls.len() >= 20 {
                return;
            }
        }
        return;
    }
    if let Some(items) = value.as_array() {
        for child in items {
            web_search_collect_source_urls(child, urls, depth + 1);
            if urls.len() >= 20 {
                return;
            }
        }
        return;
    }
    let Some(object) = value.as_object() else {
        return;
    };
    if object.get("type").and_then(Value::as_str) == Some("url_citation")
        && let Some(url) = object.get("url")
    {
        web_search_add_source_url(urls, url);
    }
    for (key, child) in object {
        if ["url", "href", "uri"].contains(&key.trim().to_ascii_lowercase().as_str()) {
            web_search_add_source_url(urls, child);
        }
        if child.is_object() || child.is_array() || child.is_string() {
            web_search_collect_source_urls(child, urls, depth + 1);
            if urls.len() >= 20 {
                return;
            }
        }
    }
}

fn web_search_provider_hosted_source_urls(value: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    web_search_collect_source_urls(value, &mut urls, 0);
    urls
}

fn web_search_python_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(value) => value.to_string(),
        other => other.to_string(),
    }
}

fn web_search_provider_hosted_call_item(item: &Value, source_urls: &[String]) -> Option<Value> {
    let item_source_urls = web_search_provider_hosted_source_urls(item);
    let mut merged_source_urls: Vec<String> = Vec::new();
    for url in item_source_urls
        .into_iter()
        .chain(source_urls.iter().cloned())
    {
        if let Some(clean) = web_search_clean_url_str(&url)
            && !merged_source_urls.iter().any(|existing| existing == &clean)
        {
            merged_source_urls.push(clean);
        }
    }
    let queries = web_search_provider_hosted_query_strings(item);
    let action = if !queries.is_empty() {
        let mut action = json!({"type": "search", "query": queries[0]});
        if queries.len() > 1 {
            action["queries"] = json!(queries);
        }
        action
    } else if !merged_source_urls.is_empty() {
        json!({"type": "openPage", "url": merged_source_urls[0]})
    } else {
        return None;
    };
    let id = item
        .get("id")
        .filter(|value| web_search_value_is_truthy(value))
        .or_else(|| {
            item.get("call_id")
                .filter(|value| web_search_value_is_truthy(value))
        })
        .map(web_search_python_string)
        .unwrap_or_else(|| {
            format!(
                "ws_provider_{}_{}",
                web_search_process_id(),
                web_search_now_ns()
            )
        });
    let status = item
        .get("status")
        .filter(|value| web_search_value_is_truthy(value))
        .map(web_search_python_string)
        .unwrap_or_else(|| "completed".to_owned());
    web_search_sanitize_call_item(
        &json!({
            "id": id,
            "type": "web_search_call",
            "status": status,
            "action": action,
        }),
        &merged_source_urls,
    )
}

pub(super) fn sanitize_response_web_search_call_items(
    response: &mut Value,
    request: Option<&Value>,
) -> bool {
    if !response.is_object() {
        return false;
    }
    let Some(output) = response.get("output").and_then(Value::as_array).cloned() else {
        return false;
    };
    let response_source_urls = web_search_provider_hosted_source_urls(response);
    let mut clean_output = Vec::with_capacity(output.len());
    let mut changed = false;
    let mut hidden_items = Vec::new();
    for item in output {
        if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
            let Some(clean_item) = web_search_sanitize_call_item(&item, &[]) else {
                changed = true;
                continue;
            };
            changed |= clean_item != item;
            clean_output.push(clean_item);
            continue;
        }
        if web_search_is_provider_hosted_item(&item) {
            if let Some(clean_item) =
                web_search_provider_hosted_call_item(&item, &response_source_urls)
            {
                clean_output.push(clean_item);
            }
            changed = true;
            continue;
        }
        if request.is_some_and(request_has_web_search_tool)
            && web_search_hidden_primary_reasoning_item(&item)
            && let Some(hidden_item) =
                web_search_hidden_call_item(&item, request, &response_source_urls, "completed")
        {
            hidden_items.push(hidden_item);
            changed = true;
            continue;
        }
        clean_output.push(item);
    }
    if !hidden_items.is_empty() {
        for index in (0..clean_output.len()).rev() {
            let clean_item = web_search_final_answer_message_item(&clean_output[index]);
            if clean_item != clean_output[index] {
                clean_output[index] = clean_item;
                break;
            }
        }
        let mut combined = hidden_items;
        combined.extend(clean_output);
        clean_output = combined;
        changed = true;
    }
    if changed {
        response["output"] = Value::Array(clean_output);
    }
    changed
}

fn web_search_is_reasoning_output_item(item: &Value) -> bool {
    if !item.is_object() {
        return false;
    }
    if item.get("type").and_then(Value::as_str) == Some("summary_text") {
        return true;
    }
    if item
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.starts_with("reasoning"))
    {
        return true;
    }
    item.get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| {
            content.iter().any(|part| {
                part.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind == "summary_text" || kind.starts_with("reasoning"))
            })
        })
}

pub(super) fn web_search_is_public_reasoning_summary_stream_event(chunk_type: &str) -> bool {
    chunk_type.starts_with("response.reasoning_summary_")
}

pub(super) fn public_reasoning_is_allowed(request: Option<&Value>) -> bool {
    request.is_some_and(super::replay::allows_public_reasoning)
}

fn web_search_summary_only_thinking_text(item: &Value) -> Option<String> {
    let summary = item.get("summary")?.as_array()?;
    for part in summary {
        for field in ["text", "summary_text"] {
            if let Some(text) = part
                .get(field)
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
            {
                return Some(text.to_owned());
            }
        }
    }
    None
}

fn web_search_sanitize_reasoning_output_item(item: &Value) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    let mut clean_item = item.clone();
    let parts = clean_item
        .get("content")
        .and_then(Value::as_array)
        .filter(|parts| !parts.is_empty())
        .cloned();
    let Some(parts) = parts else {
        if let Some(summary_text) = web_search_summary_only_thinking_text(&clean_item) {
            clean_item["content"] = json!([{
                "type": "reasoning_text",
                "text": summary_text,
            }]);
            return Some(clean_item);
        }
        if let Some(clean_item) = clean_item.as_object_mut() {
            clean_item.remove("content");
        }
        return Some(clean_item);
    };
    let readable: Vec<Value> = parts
        .into_iter()
        .filter(|part| {
            part.get("type").and_then(Value::as_str) == Some("reasoning_text")
                && part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
        })
        .collect();
    if !readable.is_empty() {
        clean_item["content"] = Value::Array(readable);
        return Some(clean_item);
    }
    if let Some(clean_item) = clean_item.as_object_mut() {
        clean_item.remove("content");
    }
    Some(clean_item)
}

fn web_search_collect_reasoning_fragments(
    value: &Value,
    fragments: &mut HashSet<String>,
    in_reasoning: bool,
) {
    match value {
        Value::Array(items) => {
            for child in items {
                web_search_collect_reasoning_fragments(child, fragments, in_reasoning);
            }
        }
        Value::Object(object) => {
            let item_type = object.get("type").and_then(Value::as_str);
            let item_is_reasoning = in_reasoning
                || item_type == Some("summary_text")
                || item_type.is_some_and(|kind| kind.starts_with("reasoning"));
            if item_is_reasoning {
                for key in ["text", "summary_text", "content", "delta"] {
                    if let Some(text) = object.get(key).and_then(Value::as_str) {
                        let text = text.trim();
                        if !text.is_empty() {
                            fragments.insert(text.to_owned());
                        }
                    }
                }
            }
            for key in ["summary", "content", "items", "output"] {
                if let Some(child) = object.get(key)
                    && (child.is_object() || child.is_array())
                {
                    web_search_collect_reasoning_fragments(child, fragments, item_is_reasoning);
                }
            }
        }
        _ => {}
    }
}

fn web_search_reasoning_text_fragments(value: &Value) -> HashSet<String> {
    let mut fragments = HashSet::new();
    web_search_collect_reasoning_fragments(value, &mut fragments, false);
    fragments
}

fn web_search_collect_message_visible_text(value: &Value, chunks: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for child in items {
                web_search_collect_message_visible_text(child, chunks);
            }
        }
        Value::Object(object) => {
            let value_type = object.get("type").and_then(Value::as_str);
            if value_type == Some("output_text") {
                if let Some(text) = object
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    chunks.push(text.to_owned());
                }
                return;
            }
            if matches!(value_type, Some("input_text" | "summary_text"))
                || value_type.is_some_and(|kind| kind.starts_with("reasoning"))
            {
                return;
            }
            if value_type == Some("refusal") {
                if let Some(refusal) = object
                    .get("refusal")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    chunks.push(refusal.to_owned());
                }
                return;
            }
            if let Some(text) = object
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                chunks.push(text.to_owned());
            }
            if let Some(content) = object.get("content")
                && (content.is_object() || content.is_array())
            {
                web_search_collect_message_visible_text(content, chunks);
            }
        }
        _ => {}
    }
}

fn web_search_message_visible_text(item: &Value) -> String {
    let mut chunks = Vec::new();
    if let Some(content) = item.get("content") {
        web_search_collect_message_visible_text(content, &mut chunks);
    }
    chunks.join("\n").trim().to_owned()
}

fn web_search_has_structured_output_item(output: &[Value]) -> bool {
    output.iter().any(|item| {
        item.is_object()
            && item.get("type").and_then(Value::as_str) != Some("message")
            && !web_search_is_reasoning_output_item(item)
    })
}

fn web_search_summary_is_nonempty(item: &Value) -> bool {
    match item.get("summary") {
        None | Some(Value::Null) => false,
        Some(Value::Array(summary)) => !summary.is_empty(),
        Some(_) => true,
    }
}

pub(super) fn sanitize_response_reasoning_items(
    response: &mut Value,
    request: Option<&Value>,
) -> bool {
    if !response.is_object() {
        return false;
    }
    let Some(output) = response.get("output").and_then(Value::as_array).cloned() else {
        return false;
    };
    let mut reasoning_fragments = HashSet::new();
    for item in &output {
        if web_search_is_reasoning_output_item(item) {
            reasoning_fragments.extend(web_search_reasoning_text_fragments(item));
        }
    }
    let has_structured_output = web_search_has_structured_output_item(&output);
    let allow_public_reasoning = public_reasoning_is_allowed(request);
    let mut clean_output = Vec::with_capacity(output.len());
    let mut changed = false;
    for item in output {
        if web_search_is_reasoning_output_item(&item) {
            if web_search_hidden_reasoning_item(&item) {
                changed = true;
                continue;
            }
            let Some(clean_reasoning_item) = web_search_sanitize_reasoning_output_item(&item)
            else {
                changed = true;
                continue;
            };
            if !allow_public_reasoning && web_search_summary_is_nonempty(&clean_reasoning_item) {
                changed = true;
                continue;
            }
            changed |= clean_reasoning_item != item;
            clean_output.push(clean_reasoning_item);
            continue;
        }
        if has_structured_output && item.get("type").and_then(Value::as_str) == Some("message") {
            let visible_text = web_search_message_visible_text(&item);
            if !reasoning_fragments.is_empty() && reasoning_fragments.contains(&visible_text) {
                changed = true;
                continue;
            }
            if visible_text.is_empty() {
                changed = true;
                continue;
            }
        }
        clean_output.push(item);
    }
    if changed {
        response["output"] = Value::Array(clean_output);
        let remove_output_text = response
            .get("output_text")
            .and_then(Value::as_str)
            .is_some_and(|text| {
                text.trim().is_empty() || reasoning_fragments.contains(text.trim())
            });
        if remove_output_text && let Some(response) = response.as_object_mut() {
            response.remove("output_text");
        }
    }
    changed
}

pub(super) fn sanitize_response_stream_payload(
    response: &mut Value,
    request: Option<&Value>,
) -> bool {
    let mut changed = sanitize_response_web_search_call_items(response, request);
    changed |= sanitize_route_response(response);
    changed |= sanitize_response_reasoning_items(response, request);
    changed
}

pub(super) fn sanitize_web_search_stream_chunk(
    value: &mut Value,
    request: Option<&Value>,
) -> ChunkOutcome {
    let Some(kind) = value.get("type").and_then(Value::as_str).map(str::to_owned) else {
        return ChunkOutcome::Unchanged;
    };
    if web_search_is_public_reasoning_summary_stream_event(&kind) {
        return if public_reasoning_is_allowed(request) {
            ChunkOutcome::Unchanged
        } else {
            ChunkOutcome::Drop
        };
    }
    if kind.starts_with("response.reasoning") {
        if kind == "response.reasoning_text.delta" && public_reasoning_is_allowed(request) {
            return ChunkOutcome::Unchanged;
        }
        return ChunkOutcome::Drop;
    }
    if matches!(
        kind.as_str(),
        "response.output_item.added" | "response.output_item.done"
    ) {
        let item = value.get("item").cloned().unwrap_or(Value::Null);
        if web_search_is_reasoning_output_item(&item) {
            if web_search_hidden_reasoning_item(&item) {
                return ChunkOutcome::Drop;
            }
            let Some(clean_item) = web_search_sanitize_reasoning_output_item(&item) else {
                return ChunkOutcome::Drop;
            };
            if !public_reasoning_is_allowed(request) && web_search_summary_is_nonempty(&clean_item)
            {
                return ChunkOutcome::Drop;
            }
            if clean_item == item {
                return ChunkOutcome::Unchanged;
            }
            value["item"] = clean_item;
            return ChunkOutcome::Changed;
        }
        if !item.is_object() {
            return ChunkOutcome::Unchanged;
        }
        let clean_item = if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
            web_search_sanitize_call_item(&item, &[])
        } else if web_search_is_provider_hosted_item(&item) {
            web_search_provider_hosted_call_item(&item, &[])
        } else {
            return ChunkOutcome::Unchanged;
        };
        let Some(clean_item) = clean_item else {
            return ChunkOutcome::Drop;
        };
        value["item"] = clean_item;
        return ChunkOutcome::Changed;
    }
    if kind.starts_with("response.web_search_call.") {
        let Some(action) = value
            .get("action")
            .filter(|action| action.is_object())
            .cloned()
        else {
            return ChunkOutcome::Unchanged;
        };
        let clean_item = web_search_sanitize_call_item(
            &json!({
                "id": value.get("item_id").cloned().unwrap_or(Value::Null),
                "type": "web_search_call",
                "status": "completed",
                "query": value.get("query").cloned().unwrap_or(Value::Null),
                "action": action,
            }),
            &[],
        );
        let Some(clean_item) = clean_item else {
            return ChunkOutcome::Drop;
        };
        value["item_id"] = clean_item.get("id").cloned().unwrap_or(Value::Null);
        value["action"] = clean_item.get("action").cloned().unwrap_or(json!({}));
        return ChunkOutcome::Changed;
    }
    if kind == "response.completed"
        && let Some(response) = value.get_mut("response")
    {
        return if sanitize_response_stream_payload(response, request) {
            ChunkOutcome::Changed
        } else {
            ChunkOutcome::Unchanged
        };
    }
    ChunkOutcome::Unchanged
}

pub(super) struct ProviderHiddenWebSearchStreamAdapter {
    request: Value,
    enabled: bool,
    seen_reasoning_ids: HashSet<String>,
    search_items: HashMap<String, Value>,
    search_order: Vec<String>,
    output_indexes: HashMap<String, i64>,
    source_urls: Vec<String>,
    next_output_index: i64,
    sequence_number: i64,
    completed_item_ids: HashSet<String>,
    started_web_search_ids: HashSet<String>,
    started_message_ids: HashSet<String>,
    started_content_parts: HashSet<(String, i64)>,
}

impl ProviderHiddenWebSearchStreamAdapter {
    pub(super) fn new(request: &Value) -> Self {
        Self {
            request: request.clone(),
            enabled: request_has_web_search_tool(request),
            seen_reasoning_ids: HashSet::new(),
            search_items: HashMap::new(),
            search_order: Vec::new(),
            output_indexes: HashMap::new(),
            source_urls: Vec::new(),
            next_output_index: 0,
            sequence_number: 0,
            completed_item_ids: HashSet::new(),
            started_web_search_ids: HashSet::new(),
            started_message_ids: HashSet::new(),
            started_content_parts: HashSet::new(),
        }
    }

    fn active(&self) -> bool {
        !self.search_items.is_empty()
    }

    fn remember_urls(&mut self, value: &Value) {
        for url in web_search_provider_hosted_source_urls(value) {
            if !self.source_urls.iter().any(|existing| existing == &url) {
                self.source_urls.push(url);
            }
        }
    }

    fn observe_sequence_number(&mut self, value: Option<&Value>) {
        if let Some(sequence_number) = value.and_then(Value::as_i64)
            && sequence_number > self.sequence_number
        {
            self.sequence_number = sequence_number;
        }
    }

    fn next_sequence_number(&mut self) -> i64 {
        self.sequence_number += 1;
        self.sequence_number
    }

    fn forward_event(&mut self, chunk: &Value, payload: Option<Value>) -> Value {
        let mut changed = payload.is_some();
        let mut payload = payload.unwrap_or_else(|| chunk.clone());
        if !payload.is_object() || payload.as_object().is_some_and(Map::is_empty) {
            return chunk.clone();
        }
        if let Some(sequence_number) = payload.get("sequence_number").and_then(Value::as_i64)
            && sequence_number < self.sequence_number
        {
            let next = self.next_sequence_number();
            payload["sequence_number"] = json!(next);
            changed = true;
        }
        if !changed {
            return chunk.clone();
        }
        payload
    }

    fn item_events(&mut self, item_id: &str, output_index: i64) -> Vec<Value> {
        let Some(item) = self.search_items.get(item_id).cloned() else {
            return Vec::new();
        };
        let action = item.get("action").cloned().unwrap_or_else(|| json!({}));
        let mut added = item;
        added["status"] = json!("in_progress");
        let mut events = vec![json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": added,
        })];
        for event_type in [
            "response.web_search_call.in_progress",
            "response.web_search_call.searching",
        ] {
            let sequence_number = self.next_sequence_number();
            events.push(json!({
                "type": event_type,
                "item_id": item_id,
                "output_index": output_index,
                "sequence_number": sequence_number,
                "action": action,
            }));
        }
        events
    }

    fn start_for_item(&mut self, item: &Value, output_index: Option<i64>) -> Vec<Value> {
        if !self.enabled || !web_search_hidden_primary_reasoning_item(item) {
            return Vec::new();
        }
        let Some(item_id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|item_id| !item_id.is_empty())
            .map(str::to_owned)
        else {
            return Vec::new();
        };
        if !self.seen_reasoning_ids.insert(item_id.clone()) {
            return Vec::new();
        }
        let output_index = output_index
            .filter(|index| *index >= 0)
            .unwrap_or(self.next_output_index);
        self.next_output_index = self.next_output_index.max(output_index + 1);
        let Some(search_item) = web_search_hidden_call_item(
            item,
            Some(&self.request),
            &self.source_urls,
            "in_progress",
        ) else {
            return Vec::new();
        };
        let Some(search_item_id) = search_item
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Vec::new();
        };
        self.search_order.push(search_item_id.clone());
        self.search_items
            .insert(search_item_id.clone(), search_item);
        self.output_indexes
            .insert(search_item_id.clone(), output_index);
        self.item_events(&search_item_id, output_index)
    }

    fn completed_events(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        for item_id in self.search_order.clone() {
            if self.completed_item_ids.contains(&item_id) {
                continue;
            }
            let Some(item) = self.search_items.get(&item_id).cloned() else {
                continue;
            };
            let output_index = self.output_indexes.get(&item_id).copied().unwrap_or(0);
            let mut completed = item;
            completed["status"] = json!("completed");
            let mut action = completed
                .get("action")
                .cloned()
                .unwrap_or_else(|| json!({}));
            web_search_apply_source_urls(&mut action, &self.source_urls);
            completed["action"] = action.clone();
            let sequence_number = self.next_sequence_number();
            events.push(json!({
                "type": "response.web_search_call.completed",
                "item_id": item_id,
                "output_index": output_index,
                "sequence_number": sequence_number,
                "action": action,
            }));
            events.push(json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": completed,
            }));
            self.search_items.insert(item_id.clone(), completed);
            self.completed_item_ids.insert(item_id);
        }
        events
    }

    fn message_start_events(&mut self, chunk: &Value, include_content_part: bool) -> Vec<Value> {
        let Some(item_id) = chunk
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|item_id| !item_id.is_empty())
            .map(str::to_owned)
        else {
            return Vec::new();
        };
        let Some(output_index) = chunk
            .get("output_index")
            .and_then(Value::as_i64)
            .filter(|index| *index >= 0)
        else {
            return Vec::new();
        };
        let content_index = chunk
            .get("content_index")
            .and_then(Value::as_i64)
            .filter(|index| *index >= 0)
            .unwrap_or(0);
        self.next_output_index = self.next_output_index.max(output_index + 1);
        let mut events = Vec::new();
        if !self.started_message_ids.contains(&item_id) {
            self.started_message_ids.insert(item_id.clone());
            events.push(json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "message",
                    "status": "in_progress",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [],
                },
            }));
        }
        let content_part_key = (item_id.clone(), content_index);
        if include_content_part && !self.started_content_parts.contains(&content_part_key) {
            self.started_content_parts.insert(content_part_key);
            events.push(json!({
                "type": "response.content_part.added",
                "item_id": item_id,
                "output_index": output_index,
                "content_index": content_index,
                "part": {
                    "type": "output_text",
                    "text": "",
                    "annotations": [],
                },
            }));
        }
        events
    }

    fn web_search_start_events(&mut self, chunk: &Value) -> Vec<Value> {
        let Some(item_id) = chunk
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|item_id| !item_id.is_empty())
            .map(str::to_owned)
        else {
            return Vec::new();
        };
        if self.started_web_search_ids.contains(&item_id) {
            return Vec::new();
        }
        let Some(output_index) = chunk
            .get("output_index")
            .and_then(Value::as_i64)
            .filter(|index| *index >= 0)
        else {
            return Vec::new();
        };
        let Some(action) = chunk
            .get("action")
            .filter(|action| action.is_object())
            .cloned()
        else {
            return Vec::new();
        };
        let Some(clean_item) = web_search_sanitize_call_item(
            &json!({
                "id": item_id,
                "type": "web_search_call",
                "status": "in_progress",
                "action": action,
            }),
            &[],
        ) else {
            return Vec::new();
        };
        self.started_web_search_ids.insert(item_id);
        self.next_output_index = self.next_output_index.max(output_index + 1);
        vec![json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": clean_item,
        })]
    }

    fn output_item_start_events(&mut self, chunk: &Value) -> Vec<Value> {
        let null = Value::Null;
        let item = chunk.get("item").unwrap_or(&null);
        let item_type = item.get("type").and_then(Value::as_str);
        let Some(item_id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|item_id| !item_id.is_empty())
            .map(str::to_owned)
        else {
            return Vec::new();
        };
        let Some(output_index) = chunk
            .get("output_index")
            .and_then(Value::as_i64)
            .filter(|index| *index >= 0)
        else {
            return Vec::new();
        };
        if item_type == Some("web_search_call") && !self.started_web_search_ids.contains(&item_id) {
            let Some(mut clean_item) = web_search_sanitize_call_item(item, &[]) else {
                return Vec::new();
            };
            clean_item["status"] = json!("in_progress");
            self.started_web_search_ids.insert(item_id);
            return vec![json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": clean_item,
            })];
        }
        if item_type == Some("message") && !self.started_message_ids.contains(&item_id) {
            return self.message_start_events(
                &json!({
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": 0,
                }),
                false,
            );
        }
        Vec::new()
    }

    fn remember_message_start(&mut self, chunk: &Value) {
        let Some(item) = chunk.get("item") else {
            return;
        };
        if item.get("type").and_then(Value::as_str) != Some("message") {
            return;
        }
        if let Some(item_id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|item_id| !item_id.is_empty())
        {
            self.started_message_ids.insert(item_id.to_owned());
        }
    }

    fn remember_web_search_start(&mut self, chunk: &Value) {
        let Some(item) = chunk.get("item") else {
            return;
        };
        if item.get("type").and_then(Value::as_str) != Some("web_search_call") {
            return;
        }
        if let Some(item_id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|item_id| !item_id.is_empty())
        {
            self.started_web_search_ids.insert(item_id.to_owned());
        }
    }

    fn remember_content_part_start(&mut self, chunk: &Value) {
        if let (Some(item_id), Some(content_index)) = (
            chunk
                .get("item_id")
                .and_then(Value::as_str)
                .filter(|item_id| !item_id.is_empty()),
            chunk
                .get("content_index")
                .and_then(Value::as_i64)
                .filter(|index| *index >= 0),
        ) {
            self.started_content_parts
                .insert((item_id.to_owned(), content_index));
        }
    }

    fn message_output_begins(chunk_type: &str, chunk: &Value) -> bool {
        if chunk_type == "response.output_item.added" {
            return chunk
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str)
                == Some("message");
        }
        matches!(
            chunk_type,
            "response.content_part.added"
                | "response.output_text.delta"
                | "response.output_text.annotation.added"
                | "response.output_text.done"
                | "response.content_part.done"
        )
    }

    fn completion_response(&self, response: &Value) -> Value {
        if !response.is_object() {
            return response.clone();
        }
        let mut payload = response.clone();
        sanitize_response_web_search_call_items(&mut payload, Some(&self.request));
        payload
    }

    pub(super) fn consume(&mut self, chunk: Value) -> Vec<Value> {
        if !self.enabled {
            return vec![chunk];
        }
        if !chunk.is_object() || chunk.as_object().is_some_and(Map::is_empty) {
            return vec![chunk];
        }
        let dumped = chunk.clone();
        self.observe_sequence_number(dumped.get("sequence_number"));
        self.remember_urls(&dumped);
        let chunk_type = dumped
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut events = Vec::new();
        if matches!(
            chunk_type.as_str(),
            "response.output_item.added"
                | "response.output_item.done"
                | "response.reasoning_item.added"
                | "response.reasoning_item.done"
        ) {
            if let Some(item) = dumped.get("item")
                && web_search_hidden_reasoning_item(item)
            {
                events.extend(
                    self.start_for_item(item, dumped.get("output_index").and_then(Value::as_i64)),
                );
                return events;
            }
        }
        if web_search_is_public_reasoning_summary_stream_event(&chunk_type) {
            if dumped
                .get("item_id")
                .is_some_and(web_search_hidden_reasoning_item_id)
            {
                return events;
            }
            events.push(self.forward_event(&chunk, None));
            return events;
        }
        if chunk_type == "response.reasoning_text.delta" {
            if dumped
                .get("item_id")
                .is_some_and(web_search_hidden_reasoning_item_id)
            {
                return events;
            }
            if public_reasoning_is_allowed(Some(&self.request)) {
                events.push(self.forward_event(&chunk, None));
            }
            return events;
        }
        if chunk_type.starts_with("response.reasoning") {
            return events;
        }
        if matches!(
            chunk_type.as_str(),
            "response.content_part.added" | "response.content_part.done"
        ) && dumped
            .get("part")
            .and_then(|part| part.get("type"))
            .and_then(Value::as_str)
            == Some("reasoning_text")
        {
            if dumped
                .get("item_id")
                .is_some_and(web_search_hidden_reasoning_item_id)
            {
                return Vec::new();
            }
            return vec![self.forward_event(&chunk, None)];
        }
        if Self::message_output_begins(&chunk_type, &dumped) {
            events.extend(self.completed_events());
        }
        let mut forwarded_payload: Option<Value> = None;
        if matches!(
            chunk_type.as_str(),
            "response.output_item.added" | "response.output_item.done"
        ) && self.active()
            && let Some(item) = dumped.get("item")
        {
            let clean_item = web_search_final_answer_message_item(item);
            if clean_item != *item {
                let mut payload = dumped.clone();
                payload["item"] = clean_item;
                forwarded_payload = Some(payload);
            }
        }
        if chunk_type == "response.output_item.done" {
            let target = forwarded_payload.as_ref().unwrap_or(&dumped);
            events.extend(self.output_item_start_events(target));
            if dumped
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str)
                == Some("message")
            {
                events.extend(self.message_start_events(
                    &json!({
                        "item_id": dumped.get("item").and_then(|item| item.get("id")).cloned().unwrap_or(Value::Null),
                        "output_index": dumped.get("output_index").cloned().unwrap_or(Value::Null),
                        "content_index": 0,
                    }),
                    true,
                ));
            }
        }
        if chunk_type == "response.output_item.added" {
            let target = forwarded_payload.as_ref().unwrap_or(&dumped);
            self.remember_message_start(target);
            self.remember_web_search_start(target);
        }
        if chunk_type.starts_with("response.web_search_call.") {
            events.extend(self.web_search_start_events(&dumped));
        }
        if chunk_type == "response.content_part.added" {
            events.extend(self.message_start_events(&dumped, false));
            self.remember_content_part_start(&dumped);
        }
        if matches!(
            chunk_type.as_str(),
            "response.output_text.delta"
                | "response.output_text.annotation.added"
                | "response.output_text.done"
                | "response.content_part.done"
        ) {
            events.extend(self.message_start_events(&dumped, true));
        }
        if chunk_type == "response.completed" {
            let completed_response = dumped.get("response").unwrap_or(&Value::Null);
            if let Some(output) = completed_response.get("output").and_then(Value::as_array) {
                for (output_index, item) in output.iter().enumerate() {
                    events.extend(self.start_for_item(item, Some(output_index as i64)));
                }
            }
            events.extend(self.completed_events());
            let mut clean = dumped.clone();
            clean["response"] = self.completion_response(completed_response);
            events.push(self.forward_event(&chunk, Some(clean)));
            return events;
        }
        events.push(self.forward_event(&chunk, forwarded_payload));
        events
    }

    pub(super) fn finalize(&mut self) -> Vec<Value> {
        self.completed_events()
    }
}

/// Strip raw tool-call text out of one response object and restore any call
/// the text carried as an output item.
///
/// This is the original `_sanitize_response_raw_tool_call_text`: the visible
/// answer loses the markup, and a call that was only ever text becomes the
/// `function_call` the client can execute.
pub(super) fn sanitize_route_response(response: &mut Value) -> bool {
    if !response.is_object() {
        return false;
    }
    let mut changed = false;
    let mut raw_tool_calls: Vec<Value> = Vec::new();

    if let Some(output_text) = response["output_text"].as_str().map(str::to_owned) {
        if response["output"]
            .as_array()
            .is_none_or(|output| output.is_empty())
        {
            raw_tool_calls = raw_dsml_tool_call_items(&output_text);
        }
        let cleaned = strip_raw_tool_call_blocks(&output_text);
        if cleaned != output_text {
            changed = true;
            if cleaned.trim().is_empty() {
                if let Some(response) = response.as_object_mut() {
                    response.remove("output_text");
                }
            } else {
                response["output_text"] = cleaned.into();
            }
        }
    }

    if let Some(output) = response["output"].as_array().cloned() {
        let mut clean_output = Vec::with_capacity(output.len());
        let mut output_changed = false;
        for mut item in output {
            if item["type"] == "message" {
                let dsml_calls = raw_dsml_tool_call_items(&message_text(&item));
                if !dsml_calls.is_empty() {
                    if sanitize_message_item(&mut item) && !message_text(&item).trim().is_empty() {
                        clean_output.push(item);
                    }
                    raw_tool_calls.extend(dsml_calls);
                    output_changed = true;
                    continue;
                }
            }
            let message_changed = sanitize_message_item(&mut item);
            let item_changed = message_changed || sanitize_reasoning_item(&mut item);
            clean_output.push(item);
            output_changed |= item_changed;
        }
        if output_changed {
            response["output"] = Value::Array(clean_output);
            changed = true;
        }
    }

    if !raw_tool_calls.is_empty() {
        let mut output = response["output"].as_array().cloned().unwrap_or_default();
        output.extend(raw_tool_calls);
        response["output"] = Value::Array(output);
        if let Some(response) = response.as_object_mut() {
            response.remove("output_text");
        }
        changed = true;
    }

    changed
}

fn merge_raw_tool_calls(response: &mut Value, collected: Vec<Value>) -> bool {
    if collected.is_empty() || !response.is_object() {
        return false;
    }
    let mut output = response["output"].as_array().cloned().unwrap_or_default();
    let key = |item: &Value| {
        (
            item["name"].as_str().unwrap_or_default().to_owned(),
            item["arguments"].as_str().unwrap_or_default().to_owned(),
        )
    };
    let mut existing: HashMap<(String, String), usize> = HashMap::new();
    for item in &output {
        if item["type"] != "function_call" {
            continue;
        }
        *existing.entry(key(item)).or_insert(0) += 1;
    }
    for item in collected {
        match existing.get_mut(&key(&item)) {
            Some(count) if *count > 0 => *count -= 1,
            _ => output.push(item),
        }
    }
    response["output"] = Value::Array(output);
    drop_empty_output_text(response);
    true
}

/// Sanitize one outbound Responses frame in place.
///
/// `Drop` means the frame carried nothing but wire protocol and must not reach
/// the client. Every other outcome reports whether the frame changed, so the
/// delivery path can keep the original bytes when it did not.
pub(super) fn sanitize_stream_chunk(
    value: &mut Value,
    filter: &mut RawToolCallTextFilter,
) -> ChunkOutcome {
    let Some(kind) = value["type"].as_str().map(str::to_owned) else {
        return ChunkOutcome::Unchanged;
    };
    match kind.as_str() {
        "response.output_text.delta" => {
            let Some(delta) = value["delta"].as_str().map(str::to_owned) else {
                return ChunkOutcome::Unchanged;
            };
            let cleaned = filter.consume(&delta);
            if cleaned == delta {
                return ChunkOutcome::Unchanged;
            }
            if cleaned.is_empty() {
                return ChunkOutcome::Drop;
            }
            value["delta"] = cleaned.into();
            ChunkOutcome::Changed
        }
        "response.output_text.done" => {
            let text = value["text"].as_str().map(str::to_owned);
            filter.finish_message(text.as_deref());
            let Some(text) = text else {
                return ChunkOutcome::Unchanged;
            };
            let cleaned = strip_raw_tool_call_blocks(&text);
            if cleaned == text {
                return ChunkOutcome::Unchanged;
            }
            value["text"] = cleaned.into();
            ChunkOutcome::Changed
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            let Some(delta) = value["delta"]
                .as_str()
                .filter(|delta| !delta.is_empty())
                .map(str::to_owned)
            else {
                return ChunkOutcome::Unchanged;
            };
            let key = reasoning_key(&kind, value);
            let cleaned = filter.reasoning_filter(&key).consume(&delta);
            if cleaned == delta {
                return ChunkOutcome::Unchanged;
            }
            if cleaned.is_empty() {
                return ChunkOutcome::Drop;
            }
            value["delta"] = cleaned.into();
            ChunkOutcome::Changed
        }
        "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
            let text = value["text"].as_str().map(str::to_owned);
            let key = reasoning_key(&kind, value);
            filter
                .reasoning_filter(&key)
                .finish_message(text.as_deref());
            let Some(text) = text else {
                return ChunkOutcome::Unchanged;
            };
            let cleaned = strip_raw_tool_call_blocks(&text);
            if cleaned == text {
                return ChunkOutcome::Unchanged;
            }
            value["text"] = cleaned.into();
            ChunkOutcome::Changed
        }
        "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
            if sanitize_text_part(&mut value["part"]) {
                ChunkOutcome::Changed
            } else {
                ChunkOutcome::Unchanged
            }
        }
        "response.content_part.added" | "response.content_part.done" => {
            if sanitize_text_part(&mut value["part"]) {
                ChunkOutcome::Changed
            } else {
                ChunkOutcome::Unchanged
            }
        }
        "response.output_item.added" | "response.output_item.done" => {
            let item = &mut value["item"];
            if sanitize_message_item(item) || sanitize_reasoning_item(item) {
                ChunkOutcome::Changed
            } else {
                ChunkOutcome::Unchanged
            }
        }
        "response.completed" => {
            let mut changed = sanitize_route_response(&mut value["response"]);
            let collected = filter.take_raw_tool_call_items();
            changed |= merge_raw_tool_calls(&mut value["response"], collected);
            if changed {
                drop_empty_output_text(&mut value["response"]);
                ChunkOutcome::Changed
            } else {
                ChunkOutcome::Unchanged
            }
        }
        _ => ChunkOutcome::Unchanged,
    }
}

#[allow(dead_code)]
fn web_search_message_item_stream_events(item: &Value, index: i64) -> Vec<Value> {
    let content = item
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .filter(|content| content.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"type": "output_text", "text": "", "annotations": []}));
    let text = content
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut added_message = item.clone();
    added_message["status"] = json!("in_progress");
    added_message["content"] = json!([]);
    let item_id = item.get("id").cloned().unwrap_or(Value::Null);
    let mut events = vec![
        json!({
            "type": "response.output_item.added",
            "output_index": index,
            "item": added_message,
        }),
        json!({
            "type": "response.content_part.added",
            "item_id": item_id,
            "output_index": index,
            "content_index": 0,
            "part": {"type": "output_text", "text": "", "annotations": []},
        }),
    ];
    if !text.is_empty() {
        events.push(json!({
            "type": "response.output_text.delta",
            "item_id": item_id,
            "output_index": index,
            "content_index": 0,
            "delta": text,
        }));
    }
    events.extend([
        json!({
            "type": "response.output_text.done",
            "item_id": item_id,
            "output_index": index,
            "content_index": 0,
            "text": text,
        }),
        json!({
            "type": "response.content_part.done",
            "item_id": item_id,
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

/// Port of the original external web-search bridge stream: turn a completed
/// Responses payload into a fully numbered SSE event list.
#[allow(dead_code)]
pub(super) fn external_web_search_bridge_stream(response: Value) -> Vec<Value> {
    let mut response = response;
    sanitize_response_web_search_call_items(&mut response, None);
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut created_response = response.clone();
    if created_response.is_object() {
        created_response["status"] = json!("in_progress");
        created_response["output"] = json!([]);
    }
    let mut sequence_number = 0i64;
    let mut encode = |mut event: Value| {
        sequence_number += 1;
        event["sequence_number"] = json!(sequence_number);
        event
    };
    let mut events = vec![encode(json!({
        "type": "response.created",
        "response": created_response,
    }))];
    for (index, item) in output.into_iter().enumerate() {
        if !item.is_object() {
            continue;
        }
        let item = if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
            match web_search_sanitize_call_item(&item, &[]) {
                Some(clean_item) => clean_item,
                None => continue,
            }
        } else {
            item
        };
        if item.get("type").and_then(Value::as_str) == Some("message") {
            for event in web_search_message_item_stream_events(&item, index as i64) {
                events.push(encode(event));
            }
            continue;
        }
        let mut added_item = item.clone();
        if added_item.get("status").and_then(Value::as_str) == Some("completed") {
            added_item["status"] = json!("in_progress");
        }
        events.push(encode(json!({
            "type": "response.output_item.added",
            "output_index": index,
            "item": added_item,
        })));
        if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
            let item_id = item.get("id").cloned().unwrap_or(Value::Null);
            for event_type in [
                "response.web_search_call.in_progress",
                "response.web_search_call.searching",
                "response.web_search_call.completed",
            ] {
                let mut lifecycle_event = json!({
                    "type": event_type,
                    "item_id": item_id,
                    "output_index": index,
                });
                if let Some(action) = item.get("action").filter(|action| action.is_object()) {
                    lifecycle_event["action"] = action.clone();
                }
                events.push(encode(lifecycle_event));
            }
        }
        events.push(encode(json!({
            "type": "response.output_item.done",
            "output_index": index,
            "item": item,
        })));
    }
    events.push(encode(json!({
        "type": "response.completed",
        "response": response,
    })));
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const M: &str = DSML_MARKER;

    fn consume_split(filter: &mut RawToolCallTextFilter, text: &str, step: usize) -> String {
        let mut visible = String::new();
        let mut start = 0usize;
        while start < text.len() {
            let mut end = (start + step).min(text.len());
            while end < text.len() && !text.is_char_boundary(end) {
                end += 1;
            }
            visible.push_str(&filter.consume(&text[start..end]));
            start = end;
        }
        visible
    }

    fn arguments(value: &Value) -> Value {
        serde_json::from_str(value["arguments"].as_str().unwrap()).unwrap()
    }

    fn unwrapped_exec() -> String {
        format!(
            "<{M} invoke name=\"exec\">\n<{M} parameter name=\"cmd\" string=\"true\">ls /tmp</{M} parameter>\n<{M} parameter name=\"max_output_tokens\" string=\"false\">5000</{M} parameter>"
        )
    }

    #[test]
    fn inline_tool_tag_explanation_is_not_truncated() {
        let text = "The filter only knows `<tool_call>`; this is an explanation.";
        let mut filter = RawToolCallTextFilter::new();
        let visible: String = text
            .chars()
            .map(|ch| filter.consume(&ch.to_string()))
            .collect();
        assert_eq!(visible, text);
        assert_eq!(strip_raw_tool_call_blocks(text), text);
        assert_eq!(strip_raw_tool_call_blocks("."), ".");
    }

    #[test]
    fn a_dsml_parameter_that_is_not_json_after_all_stays_text() {
        let call = |body: &str| {
            format!(
                "<{M} calls><{M} invoke name=\"shell\"><{M} parameter name=\"timeout\" string=\"false\">{body}</{M} parameter></{M} invoke></{M} calls>"
            )
        };
        let parsed = raw_dsml_tool_call_items(&call("295"));
        assert_eq!(parsed.len(), 1);
        assert_eq!(arguments(&parsed[0]), json!({"timeout": 295}));
        let kept = raw_dsml_tool_call_items(&call("sleep 295"));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["name"], "shell");
        assert_eq!(arguments(&kept[0]), json!({"timeout": "sleep 295"}));
    }

    #[test]
    fn fenced_dsml_example_is_not_a_tool_call() {
        let raw =
            format!("<{M} calls>\n<{M} invoke name=\"save_report\">\n</{M} invoke>\n</{M} calls>");
        let text = format!("```xml\n{raw}\n```");
        assert!(raw_dsml_tool_call_items(&text).is_empty());
        assert_eq!(strip_raw_tool_call_blocks(&text), text);
    }

    #[test]
    fn fenced_dsml_invoke_example_is_not_a_tool_call() {
        let raw =
            format!("<{M} invoke name=\"exec\"><{M} parameter name=\"cmd\">ls</{M} parameter>");
        let text = format!("```xml\n{raw}\n```");
        assert!(raw_dsml_tool_call_items(&text).is_empty());
        assert_eq!(strip_raw_tool_call_blocks(&text), text);
    }

    #[test]
    fn dsml_invoke_without_calls_wrapper_is_parsed() {
        let raw = unwrapped_exec();
        let items = raw_dsml_tool_call_items(&raw);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "exec");
        assert_eq!(
            arguments(&items[0]),
            json!({"cmd": "ls /tmp", "max_output_tokens": 5000})
        );
        assert_eq!(strip_raw_tool_call_blocks(&raw), "");
    }

    #[test]
    fn dsml_invoke_without_calls_wrapper_hides_every_split() {
        let raw = format!(
            "<{M} invoke name=\"exec\">\n<{M} parameter name=\"cmd\" string=\"true\">ls /tmp</{M} parameter>"
        );
        for step in [1usize, 2, 3, 5, 11, raw.len()] {
            let mut filter = RawToolCallTextFilter::new();
            let visible = consume_split(&mut filter, &raw, step);
            assert_eq!(visible, "", "step {step}");
            assert!(!visible.contains("DSML"), "step {step}");
            let items = filter.take_raw_tool_call_items();
            assert_eq!(items.len(), 1, "step {step}");
            assert_eq!(items[0]["name"], "exec", "step {step}");
        }
    }

    #[test]
    fn orphan_dsml_closing_tags_are_dropped() {
        let raw = format!("answer\n</{M} parameter></{M} invoke>");
        assert_eq!(strip_raw_tool_call_blocks(&raw), "answer\n");
        let mut filter = RawToolCallTextFilter::new();
        let visible: String = raw
            .chars()
            .map(|ch| filter.consume(&ch.to_string()))
            .collect();
        assert_eq!(visible, "answer\n");
    }

    #[test]
    fn raw_dsml_tool_call_does_not_leave_orphan_period() {
        let content = [
            ".\n\n".to_owned(),
            format!("<{M} calls>\n"),
            format!("<{M} invoke name=\"exec_command\">\n"),
            format!("<{M} parameter name=\"cmd\">sleep 295</{M} parameter>\n"),
            format!("</{M} invoke>\n</{M} calls>"),
        ];
        let mut filter = RawToolCallTextFilter::new();
        let mut visible = String::new();
        for delta in &content {
            let mut value = json!({"type":"response.output_text.delta","delta":delta});
            if sanitize_stream_chunk(&mut value, &mut filter) != ChunkOutcome::Drop {
                visible.push_str(value["delta"].as_str().unwrap());
            }
        }
        assert_eq!(visible, "");
        let items = filter.take_raw_tool_call_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "exec_command");
        let joined = format!(".\n\n{}", content[1..].concat());
        assert_eq!(strip_raw_tool_call_blocks(&joined), "");
    }

    #[test]
    fn response_sanitizer_converts_unwrapped_dsml_invoke_and_cleans_reasoning() {
        let raw =
            format!("<{M} invoke name=\"exec\"><{M} parameter name=\"cmd\">ls</{M} parameter>");
        let mut response = json!({
            "id":"resp_1",
            "status":"completed",
            "output_text":raw,
            "output":[
                {
                    "id":"rs_1",
                    "type":"reasoning",
                    "status":"completed",
                    "summary":[{"type":"summary_text","text":format!("thinking {raw}")}],
                },
                {
                    "id":"msg_1",
                    "type":"message",
                    "status":"completed",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":raw}],
                },
            ],
        });
        assert!(sanitize_route_response(&mut response));
        let serialized = response.to_string();
        assert!(!serialized.contains("DSML"));
        let types: Vec<&str> = response["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["reasoning", "function_call"]);
        assert_eq!(response["output"][0]["summary"][0]["text"], "thinking ");
        assert_eq!(response["output"][1]["name"], "exec");
        assert_eq!(arguments(&response["output"][1]), json!({"cmd": "ls"}));
    }

    #[test]
    fn completed_frame_gains_the_call_the_deltas_held() {
        let raw = unwrapped_exec();
        let mut filter = RawToolCallTextFilter::new();
        let visible = consume_split(&mut filter, &raw, 7);
        assert_eq!(visible, "");

        let mut done = json!({"type":"response.output_text.done","text":raw});
        assert_eq!(
            sanitize_stream_chunk(&mut done, &mut filter),
            ChunkOutcome::Changed
        );
        assert_eq!(done["text"], "");

        let mut completed = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_dsml_invoke",
                "status":"completed",
                "output_text":raw,
                "output":[{
                    "id":"msg_dsml_invoke",
                    "type":"message",
                    "status":"completed",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":raw}],
                }],
            },
        });
        assert_eq!(
            sanitize_stream_chunk(&mut completed, &mut filter),
            ChunkOutcome::Changed
        );
        let response = &completed["response"];
        assert!(response.get("output_text").is_none());
        let output = response["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[0]["name"], "exec");
        assert_eq!(
            arguments(&output[0]),
            json!({"cmd": "ls /tmp", "max_output_tokens": 5000})
        );
        assert!(!completed.to_string().contains("DSML"));
    }

    #[test]
    fn completed_call_already_on_the_wire_is_not_duplicated() {
        let raw = format!(
            "<{M} calls>\n<{M} invoke name=\"exec_command\">\n<{M} parameter name=\"cmd\">sleep 295</{M} parameter>\n</{M} invoke>\n</{M} calls>"
        );
        let mut filter = RawToolCallTextFilter::new();
        let visible = consume_split(&mut filter, &raw, 5);
        assert_eq!(visible, "");

        let existing = json!({
            "id":"fc_1",
            "call_id":"call_1",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"{\"cmd\":\"sleep 295\"}",
            "status":"completed",
        });
        let mut completed = json!({
            "type":"response.completed",
            "response":{"id":"resp_x","status":"completed","output":[existing]},
        });
        sanitize_stream_chunk(&mut completed, &mut filter);
        let calls: Vec<&Value> = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], "fc_1");
    }

    #[test]
    fn reasoning_summary_loses_the_dsml_and_keeps_the_answer() {
        let leaked =
            format!("<{M} invoke name=\"exec\"><{M} parameter name=\"cmd\">ls</{M} parameter>");
        let mut filter = RawToolCallTextFilter::new();
        let mut visible = String::new();
        let mut start = 0usize;
        while start < leaked.len() {
            let mut end = (start + 9).min(leaked.len());
            while end < leaked.len() && !leaked.is_char_boundary(end) {
                end += 1;
            }
            let mut value = json!({
                "type":"response.reasoning_summary_text.delta",
                "item_id":"rs_1",
                "summary_index":0,
                "delta":&leaked[start..end],
            });
            if sanitize_stream_chunk(&mut value, &mut filter) != ChunkOutcome::Drop {
                visible.push_str(value["delta"].as_str().unwrap());
            }
            start = end;
        }
        assert_eq!(visible, "");

        let mut done = json!({
            "type":"response.reasoning_summary_text.done",
            "item_id":"rs_1",
            "summary_index":0,
            "text":leaked,
        });
        sanitize_stream_chunk(&mut done, &mut filter);
        assert_eq!(done["text"], "");

        let mut part = json!({
            "type":"response.reasoning_summary_part.done",
            "item_id":"rs_1",
            "summary_index":0,
            "part":{"type":"summary_text","text":leaked},
        });
        assert_eq!(
            sanitize_stream_chunk(&mut part, &mut filter),
            ChunkOutcome::Changed
        );
        assert_eq!(part["part"]["text"], "");

        let mut item = json!({
            "type":"response.output_item.done",
            "output_index":0,
            "item":{
                "id":"rs_1",
                "type":"reasoning",
                "status":"completed",
                "summary":[{"type":"summary_text","text":leaked}],
            },
        });
        assert_eq!(
            sanitize_stream_chunk(&mut item, &mut filter),
            ChunkOutcome::Changed
        );
        assert_eq!(item["item"]["summary"][0]["text"], "");

        let mut answer = json!({"type":"response.output_text.delta","delta":"done"});
        assert_eq!(
            sanitize_stream_chunk(&mut answer, &mut filter),
            ChunkOutcome::Unchanged
        );
        assert_eq!(answer["delta"], "done");

        let mut completed = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_reason",
                "status":"completed",
                "output_text":"done",
                "output":[
                    {"id":"rs_1","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":leaked}]},
                    {"id":"msg_1","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"done"}]},
                ],
            },
        });
        assert_eq!(
            sanitize_stream_chunk(&mut completed, &mut filter),
            ChunkOutcome::Changed
        );
        assert!(!completed.to_string().contains("DSML"));
        assert_eq!(completed["response"]["output_text"], "done");
    }

    #[test]
    fn plain_prose_streams_through_untouched() {
        let mut filter = RawToolCallTextFilter::new();
        let mut visible = String::new();
        for delta in ["Checking ", "the file.\n", "Then <thinking> nothing."] {
            let mut value = json!({"type":"response.output_text.delta","delta":delta});
            assert_eq!(
                sanitize_stream_chunk(&mut value, &mut filter),
                ChunkOutcome::Unchanged
            );
            visible.push_str(value["delta"].as_str().unwrap());
        }
        assert_eq!(visible, "Checking the file.\nThen <thinking> nothing.");
        assert!(filter.take_raw_tool_call_items().is_empty());
    }

    #[test]
    fn provider_citation_suffix_is_removed_from_source_url() {
        assert_eq!(
            web_search_clean_url_str("https://example.test/page[[1]](https://example.test/page)")
                .as_deref(),
            Some("https://example.test/page")
        );
        assert_eq!(
            web_search_clean_url_str("https://example.test/page.[[1]](https://example.test/page)")
                .as_deref(),
            Some("https://example.test/page")
        );
        assert_eq!(
            web_search_clean_url_str("https://example.test/wiki/(topic)").as_deref(),
            Some("https://example.test/wiki/(topic)")
        );
        assert_eq!(
            web_search_clean_url_str("https://example.test/page)").as_deref(),
            Some("https://example.test/page")
        );
    }

    #[test]
    fn sanitize_response_maps_openrouter_hosted_search_output_item() {
        let mut response = json!({
            "id": "resp_hosted",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "id": "or_search_1",
                    "type": "openrouter:web_search",
                    "status": "completed",
                    "query": "latest Python release",
                    "results": [{
                        "type": "search",
                        "url": "https://www.python.org/downloads/",
                        "title": "Python Releases"
                    }]
                },
                {
                    "id": "msg_1",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "Python 3.14.2 is current.",
                        "annotations": [{
                            "type": "url_citation",
                            "url": "https://www.python.org/downloads/"
                        }]
                    }]
                }
            ]
        });
        assert!(sanitize_response_stream_payload(&mut response, None));
        let output = response["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "web_search_call");
        assert_eq!(output[0]["query"], "latest Python release");
        assert_eq!(output[0]["action"]["type"], "search");
        assert_eq!(output[0]["action"]["query"], "latest Python release");
        assert_eq!(
            output[0]["action"]["sources"][0]["url"],
            "https://www.python.org/downloads/"
        );
    }

    #[test]
    fn unconvertible_hosted_search_item_is_dropped_from_response() {
        let mut response = json!({
            "id": "resp_hosted",
            "object": "response",
            "status": "completed",
            "output": [
                {"id": "or_search_1", "type": "openrouter:web_search", "status": "completed"},
                {"id": "msg_1", "type": "message", "status": "completed", "role": "assistant",
                 "content": [{"type": "output_text", "text": "Done.", "annotations": []}]}
            ]
        });
        assert!(sanitize_response_stream_payload(&mut response, None));
        assert_eq!(
            response["output"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["message"]
        );
        let mut chunk = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {"id":"or_search_1","type":"openrouter:web_search","status":"completed"}
        });
        assert_eq!(
            sanitize_web_search_stream_chunk(&mut chunk, None),
            ChunkOutcome::Drop
        );
    }

    #[test]
    fn a_named_reasoning_summary_is_what_asks_for_thinking() {
        for summary in ["auto", "concise", "detailed", "raw"] {
            assert!(public_reasoning_is_allowed(Some(&json!({
                "reasoning": {"effort": "max", "summary": summary}
            }))));
        }
        assert!(public_reasoning_is_allowed(Some(&json!({
            "model_reasoning_summary": "concise"
        }))));
        for reasoning in [
            None,
            Some(json!({})),
            Some(json!({"effort": "max"})),
            Some(json!({"effort": "max", "summary": null})),
            Some(json!({"effort": "max", "summary": "none"})),
            Some(json!({"effort": "max", "summary": "off"})),
        ] {
            let request = match reasoning {
                Some(reasoning) => json!({"reasoning": reasoning}),
                None => json!({}),
            };
            assert!(!public_reasoning_is_allowed(Some(&request)));
        }
        assert!(!public_reasoning_is_allowed(None));
    }

    #[test]
    fn synthetic_provider_hidden_search_is_exposed_as_standard_lifecycle() {
        let request = json!({
            "tools": [{"type": "web_search"}],
            "input": "Find the synthetic source.",
            "stream": true
        });
        let response = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_synthetic",
                "object": "response",
                "status": "completed",
                "output": [
                    {"id": "tco_synthetic-0", "type": "reasoning",
                     "summary": [{"type": "summary_text", "text": "private"}]},
                    {"id": "msg_synthetic", "type": "message", "status": "completed",
                     "role": "assistant", "content": [{
                         "type": "output_text",
                         "text": "Answer with a source.",
                         "annotations": [{"type": "url_citation", "url": "https://example.test/source"}]
                     }]}
                ]
            }
        });
        let mut adapter = ProviderHiddenWebSearchStreamAdapter::new(&request);
        let chunks = adapter.consume(response);
        let types: Vec<&str> = chunks
            .iter()
            .filter_map(|chunk| chunk["type"].as_str())
            .collect();
        assert_eq!(
            &types[..4],
            [
                "response.output_item.added",
                "response.web_search_call.in_progress",
                "response.web_search_call.searching",
                "response.web_search_call.completed"
            ]
        );
        assert!(types.contains(&"response.output_item.done"));
        assert_eq!(*types.last().unwrap(), "response.completed");
        let completed = chunks.last().unwrap()["response"]["output"]
            .as_array()
            .unwrap();
        assert!(!completed.iter().any(|item| item["id"] == "tco_synthetic-0"));
        let search_items: Vec<_> = completed
            .iter()
            .filter(|item| item["type"] == "web_search_call")
            .collect();
        assert_eq!(search_items.len(), 1);
        assert_eq!(search_items[0]["action"]["query"], "Web search");
        assert_eq!(
            search_items[0]["action"]["sources"][0]["url"],
            "https://example.test/source"
        );
        assert!(
            !chunks
                .iter()
                .any(|chunk| chunk.to_string().contains("Find the synthetic source."))
        );
    }

    #[test]
    fn synthetic_hidden_search_only_primary_item_is_converted() {
        let request = json!({"tools": [{"type": "web_search"}], "input": "synthetic query"});
        let mut response = json!({"output": [
            {"id": "tco_synthetic-0", "type": "reasoning"},
            {"id": "tco_synthetic-1", "type": "reasoning"}
        ]});
        assert!(sanitize_response_stream_payload(
            &mut response,
            Some(&request)
        ));
        let output = response["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "web_search_call");
        assert_eq!(output[0]["action"]["query"], "Web search");
    }

    #[test]
    fn regular_reasoning_and_missing_tool_are_not_hidden_search() {
        let mut regular = json!({"output": [{"id": "rs_synthetic", "type": "reasoning"}]});
        sanitize_response_stream_payload(&mut regular, Some(&json!({"input": "x"})));
        assert!(
            !regular["output"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "web_search_call")
        );
        let mut hidden = json!({"output": [{"id": "tco_synthetic-0", "type": "reasoning"}]});
        sanitize_response_stream_payload(&mut hidden, Some(&json!({"input": "x"})));
        assert!(hidden["output"].as_array().unwrap().is_empty());
    }

    #[test]
    fn raw_reasoning_delta_is_forwarded_when_a_summary_was_requested() {
        let event = json!({
            "type": "response.reasoning_text.delta",
            "item_id": "rs-visible",
            "output_index": 0,
            "content_index": 0,
            "delta": "one step"
        });
        let mut adapter = ProviderHiddenWebSearchStreamAdapter::new(&json!({
            "tools": [{"type": "web_search"}],
            "reasoning": {"effort": "high", "summary": "auto"}
        }));
        assert_eq!(adapter.consume(event.clone()).len(), 1);
        let mut private = ProviderHiddenWebSearchStreamAdapter::new(&json!({
            "tools": [{"type": "web_search"}]
        }));
        assert!(private.consume(event).is_empty());
    }

    #[test]
    fn hidden_provider_search_preserves_existing_message_lifecycle() {
        let mut adapter = ProviderHiddenWebSearchStreamAdapter::new(&json!({
            "tools": [{"type": "web_search"}]
        }));
        let events = [
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"id":"tco_existing-0","type":"reasoning"}}),
            json!({"type":"response.output_item.added","output_index":1,
                "item":{"id":"msg_existing","type":"message","status":"in_progress",
                    "role":"assistant","content":[]}}),
            json!({"type":"response.content_part.added","item_id":"msg_existing",
                "output_index":1,"content_index":0,
                "part":{"type":"output_text","text":"","annotations":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_existing",
                "output_index":1,"content_index":0,"delta":"visible"}),
        ];
        let mut chunks = Vec::new();
        for event in events {
            chunks.extend(adapter.consume(event));
        }
        let message_starts: Vec<_> = chunks
            .iter()
            .filter(|chunk| {
                chunk["type"] == "response.output_item.added" && chunk["item"]["type"] == "message"
            })
            .collect();
        let content_starts: Vec<_> = chunks
            .iter()
            .filter(|chunk| chunk["type"] == "response.content_part.added")
            .collect();
        assert_eq!(message_starts.len(), 1);
        assert_eq!(content_starts.len(), 1);
        assert_eq!(message_starts[0]["item"]["id"], "msg_existing");
        assert_eq!(message_starts[0]["item"]["phase"], "final_answer");
        assert_eq!(content_starts[0]["item_id"], "msg_existing");
    }

    #[test]
    fn standard_search_and_message_missing_starts_are_synthesized() {
        let mut adapter = ProviderHiddenWebSearchStreamAdapter::new(&json!({
            "tools": [{"type": "web_search"}]
        }));
        let chunks = [
            adapter.consume(json!({
                "type":"response.output_item.done","output_index":0,
                "item":{"id":"ws_missing_start","type":"web_search_call","status":"completed",
                    "action":{"type":"search","query":"Suzhou weather"}}
            })),
            adapter.consume(json!({
                "type":"response.output_text.delta","item_id":"msg_missing_start",
                "output_index":1,"content_index":0,"delta":"Sunny"
            })),
        ]
        .concat();
        let search_done = chunks
            .iter()
            .position(|chunk| {
                chunk["type"] == "response.output_item.done"
                    && chunk["item"]["type"] == "web_search_call"
            })
            .unwrap();
        assert_eq!(
            chunks[search_done - 1]["type"],
            "response.output_item.added"
        );
        assert_eq!(chunks[search_done - 1]["item"]["id"], "ws_missing_start");
        let delta = chunks
            .iter()
            .position(|chunk| chunk["type"] == "response.output_text.delta")
            .unwrap();
        assert_eq!(
            chunks[delta - 2..=delta]
                .iter()
                .map(|chunk| chunk["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta"
            ]
        );
        assert_eq!(chunks[delta - 2]["item"]["phase"], "final_answer");
    }

    #[test]
    fn hidden_provider_search_sequence_numbers_follow_upstream_stream() {
        let mut adapter = ProviderHiddenWebSearchStreamAdapter::new(&json!({
            "tools": [{"type": "web_search"}]
        }));
        let events = [
            json!({"type":"response.created","sequence_number":40,
                "response":{"id":"resp_seq","object":"response","status":"in_progress","output":[]}}),
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"id":"tco_seq-0","type":"reasoning"}}),
            json!({"type":"response.output_text.delta","output_index":9,
                "item_id":"msg_seq","content_index":0,"sequence_number":77,"delta":"stub"}),
            json!({"type":"response.output_text.annotation.added","output_index":9,
                "item_id":"msg_seq","content_index":0,"sequence_number":78,
                "annotation":{"type":"url_citation","url":"https://example.test/source"}}),
            json!({"type":"response.completed","sequence_number":79,"response":{
            "id":"resp_seq","object":"response","status":"completed","output":[
                {"id":"tco_seq-0","type":"reasoning"},
                {"id":"msg_seq","type":"message","status":"completed","role":"assistant",
                 "content":[{"type":"output_text","text":"Native answer.",
                    "annotations":[{"type":"url_citation","url":"https://example.test/source"}]}]}
            ]}}),
        ];
        let mut chunks = Vec::new();
        for event in events {
            chunks.extend(adapter.consume(event));
        }
        let web_events: Vec<_> = chunks
            .iter()
            .filter(|chunk| {
                matches!(
                    chunk["type"].as_str(),
                    Some(
                        "response.web_search_call.in_progress"
                            | "response.web_search_call.searching"
                            | "response.web_search_call.completed"
                    )
                )
            })
            .collect();
        assert_eq!(
            web_events
                .iter()
                .map(|chunk| chunk["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "response.web_search_call.in_progress",
                "response.web_search_call.searching",
                "response.web_search_call.completed"
            ]
        );
        assert!(web_events[0]["sequence_number"].as_i64().unwrap() >= 41);
        assert_eq!(
            web_events[1]["sequence_number"].as_i64().unwrap(),
            web_events[0]["sequence_number"].as_i64().unwrap() + 1
        );
        assert_eq!(web_events[2]["sequence_number"], 78);
        let numbers: Vec<i64> = chunks
            .iter()
            .filter_map(|chunk| chunk["sequence_number"].as_i64())
            .collect();
        let mut sorted = numbers.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(numbers, sorted);
    }

    #[test]
    fn hidden_provider_search_completes_before_message_start() {
        let mut adapter = ProviderHiddenWebSearchStreamAdapter::new(&json!({
            "tools": [{"type": "web_search"}]
        }));
        let mut chunks = Vec::new();
        for event in [
            json!({"type":"response.output_item.added","output_index":3,
                "item":{"id":"tco_order-0","type":"reasoning"}}),
            json!({"type":"response.output_item.added","output_index":9,
                "item":{"id":"msg_order","type":"message","status":"in_progress",
                    "role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_order",
                "output_index":9,"content_index":0,"delta":"visible"}),
        ] {
            chunks.extend(adapter.consume(event));
        }
        let search_done = chunks
            .iter()
            .position(|chunk| {
                chunk["type"] == "response.output_item.done"
                    && chunk["item"]["type"] == "web_search_call"
            })
            .unwrap();
        let message_start = chunks
            .iter()
            .position(|chunk| {
                chunk["type"] == "response.output_item.added" && chunk["item"]["type"] == "message"
            })
            .unwrap();
        assert!(search_done < message_start);
        assert_eq!(chunks[search_done]["output_index"], 3);
        assert_eq!(chunks[message_start]["output_index"], 9);
        assert_eq!(chunks[message_start]["item"]["phase"], "final_answer");
    }

    #[test]
    fn sanitize_response_reasoning_strips_hidden_and_unrequested_summary_items() {
        let mut response = json!({"output": [
            {"id":"rs_1","type":"reasoning",
             "summary":[{"type":"summary_text","text":"Thinking"}],
             "content":[{"type":"reasoning_text","text":"Thinking"}]},
            {"id":"msg_1","type":"message","role":"assistant","content":[
                {"type":"output_text","text":"Thinking"}
            ]},
            {"id":"call_1","type":"function_call","name":"exec","arguments":"{}"}
        ]});
        assert!(sanitize_response_reasoning_items(
            &mut response,
            Some(&json!({}))
        ));
        assert_eq!(
            response["output"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["function_call"]
        );
        let mut requested = json!({"output": [
            {"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"Thinking"}]},
            {"id":"msg_1","type":"message","role":"assistant","content":[
                {"type":"output_text","text":"Answer"}
            ]}
        ]});
        assert!(sanitize_response_reasoning_items(
            &mut requested,
            Some(&json!({"reasoning":{"summary":"auto"}}))
        ));
        assert_eq!(requested["output"][0]["content"][0]["text"], "Thinking");
    }

    #[test]
    fn reasoning_stream_events_follow_the_public_policy() {
        let allowed = json!({"reasoning": {"summary": "auto"}});
        let mut delta = json!({"type":"response.reasoning_text.delta","delta":"one"});
        assert_eq!(
            sanitize_web_search_stream_chunk(&mut delta, Some(&allowed)),
            ChunkOutcome::Unchanged
        );
        assert_eq!(
            sanitize_web_search_stream_chunk(&mut delta, None),
            ChunkOutcome::Drop
        );
        let mut summary_delta = json!({"type":"response.reasoning_summary_text.delta","delta":"x"});
        assert_eq!(
            sanitize_web_search_stream_chunk(&mut summary_delta, Some(&allowed)),
            ChunkOutcome::Unchanged
        );
        assert_eq!(
            sanitize_web_search_stream_chunk(&mut summary_delta, None),
            ChunkOutcome::Drop
        );
    }

    #[test]
    fn bridge_stream_numbers_every_event_from_one_counter() {
        let response = json!({
            "id": "resp_bridge",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "id": "ws_1",
                    "type": "web_search_call",
                    "status": "completed",
                    "action": {"type": "search", "query": "latest Python"}
                },
                {
                    "id": "msg_1",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Python 3.14.", "annotations": []}]
                }
            ]
        });
        let events = external_web_search_bridge_stream(response);
        assert_eq!(
            events
                .iter()
                .map(|event| event["sequence_number"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            (1..=events.len() as i64).collect::<Vec<_>>()
        );
        assert!(
            events
                .iter()
                .any(|event| { event["type"] == "response.web_search_call.completed" })
        );
    }
}
