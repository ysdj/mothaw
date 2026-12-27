//! Recognize leaked DeepSeek planning prose in assistant text and filter Responses streams.

use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const LEAD_INS: [&str; 10] = [
    "now", "ok", "okay", "so", "well", "wait", "hmm", "great", "good", "alright",
];
const OPENERS: &[&[&str]] = &[
    &["let", "me"],
    &["let", "us"],
    &["i", "need"],
    &["we", "need"],
    &["the", "user"],
    &["user", "had"],
    &["user", "has"],
    &["user", "asked"],
    &["user", "asks"],
    &["user", "wants"],
    &["user", "said"],
    &["user", "is"],
    &["user", "was"],
    &["user", "needs"],
    &["user", "likely"],
    &["need"],
];
const OBSERVATION_OPENERS: &[&[&str]] = &[
    &["the", "tool", "output"],
    &["tool", "output"],
    &["the", "output", "shows"],
    &["the", "docs", "say"],
];
const SELF_TALK: &[&[&str]] = &[
    &["i", "need"],
    &["i", "must"],
    &["i", "should"],
    &["i", "can"],
    &["we", "need"],
    &["we", "should"],
    &["we", "can"],
    &["let", "me"],
    &["let", "us"],
];
const SELF_TALK_MINIMUM: usize = 2;

const TOOL_PREFIX: &str = "[Tool result for ";
static TOOL_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[Tool result for [A-Za-z0-9_.:-]{1,128}\]:").unwrap());
static TOOL_LABEL_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_.:-]{0,128}\]?\z").unwrap());
const ASSISTANT_LABEL: &str = "[Assistant]:";
static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(`{3,}|~{3,})([^\r\n]*)").unwrap());
const CONTROL_INTRO: &str = "wait — i just realized i emitted ";
const CONTROL_LABELS: [&str; 5] = [
    "<user_request>",
    "continue from the latest state in the attached `message.txt`",
    "[system instruction",
    "highest priority]",
    "the only execution channel",
];
static CONTROL_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|\n)[ \t]*let's emit [^\r\n]+ and nothing else\.[ \t\r\n]*\z").unwrap()
});
const CONTROL_PREFIX_LIMIT: usize = 2048;
const CONTROL_TEXT_LIMIT: usize = 8192;
const FUSED_RECEIPT_PREFIX_LIMIT: usize = 1024;
static FUSED_RECEIPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^ {0,3}Remember:[ \t]+output ONLY[ \t]+block\(s\)![ \t]+(?:\[Tool result for )?(?:functions\.)?exec_command\]:[ \t]+✅ 命令成功（exit 0）。输出：[ \t]*\r?$",
    )
    .unwrap()
});

static LETS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\blet's\b").unwrap());
static POSSESSIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([a-z])'s\b").unwrap());
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z]+").unwrap());

fn planning_words(text: &str) -> Vec<String> {
    let lowered = text.replace('\u{2019}', "'").to_lowercase();
    let lowered = LETS.replace_all(&lowered, "let us");
    let lowered = POSSESSIVE.replace_all(&lowered, "$1");
    WORD.find_iter(&lowered)
        .map(|m| m.as_str().to_owned())
        .collect()
}

pub(super) fn leaked_planning_text(text: &str, partial: bool) -> bool {
    if text.trim().is_empty() {
        return partial;
    }
    let stripped = text.trim_start();
    if !stripped
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
    {
        return false;
    }
    let words = planning_words(stripped);
    if words.is_empty() {
        return partial;
    }
    let mut index = 0;
    while index < words.len() && LEAD_INS.contains(&words[index].as_str()) {
        index += 1;
    }
    let words = &words[index..];
    if words.is_empty() {
        return partial;
    }
    for opener in OPENERS {
        if words.len() >= opener.len()
            && words[..opener.len()]
                .iter()
                .map(String::as_str)
                .eq(opener.iter().copied())
        {
            return true;
        }
        if partial && words.len() <= opener.len() {
            let last = words.len() - 1;
            if words.iter().enumerate().all(|(position, word)| {
                if position == last {
                    opener[position].starts_with(word.as_str())
                } else {
                    opener[position] == word.as_str()
                }
            }) {
                return true;
            }
        }
    }
    for opener in OBSERVATION_OPENERS {
        if words.len() >= opener.len()
            && words[..opener.len()]
                .iter()
                .map(String::as_str)
                .eq(opener.iter().copied())
        {
            if partial {
                return true;
            }
            let cues = SELF_TALK
                .iter()
                .filter(|cue| {
                    words
                        .windows(cue.len())
                        .any(|window| window.iter().map(String::as_str).eq(cue.iter().copied()))
                })
                .count();
            return cues >= SELF_TALK_MINIMUM;
        }
        if partial && words.len() <= opener.len() {
            let last = words.len() - 1;
            if words.iter().enumerate().all(|(position, word)| {
                if position == last {
                    opener[position].starts_with(word.as_str())
                } else {
                    opener[position] == word.as_str()
                }
            }) {
                return true;
            }
        }
    }
    false
}

fn char_len(text: &str) -> usize {
    text.chars().count()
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

fn has_fused_receipt(text: &str) -> bool {
    let mut prefix: String = text.chars().take(FUSED_RECEIPT_PREFIX_LIMIT).collect();
    if char_len(text) > char_len(&prefix) {
        prefix = prefix
            .rsplit_once('\n')
            .map(|(before, _)| before.to_owned())
            .unwrap_or_default();
    }
    if !FUSED_RECEIPT.is_match(&prefix) {
        return false;
    }
    let mut fence = String::new();
    for line in prefix.split('\n') {
        let probe = line.trim_start_matches(' ');
        if char_len(line) - char_len(probe) > 3 {
            continue;
        }
        if fence.is_empty()
            && FUSED_RECEIPT
                .find(line)
                .is_some_and(|found| found.start() == 0 && found.end() == line.len())
        {
            return true;
        }
        fence = fence_after(&fence, probe);
    }
    false
}

fn control_transcript(text: &str, partial: bool, check_fused_receipt: bool) -> bool {
    if char_len(text) > CONTROL_TEXT_LIMIT {
        return false;
    }
    if check_fused_receipt
        && ((partial && char_len(text) < FUSED_RECEIPT_PREFIX_LIMIT) || has_fused_receipt(text))
    {
        return true;
    }
    let original = text.to_owned();
    let mut text = original.clone();
    let chars: Vec<char> = text.chars().collect();
    if let Some((tag, _, end)) = super::reasoning_wrapper::wrapper_opener(&chars) {
        let after: String = chars[end..].iter().collect();
        let after = after.trim_end();
        let suffix = format!("</{tag}>");
        text = after.strip_suffix(&suffix).unwrap_or(after).to_owned();
    } else if partial && super::reasoning_wrapper::opener_incomplete(&original) {
        return true;
    }
    let text = text.trim_start();
    let prefix: String = text
        .chars()
        .take(CONTROL_PREFIX_LIMIT)
        .collect::<String>()
        .to_lowercase();
    if !prefix.starts_with(CONTROL_INTRO) {
        return partial && CONTROL_INTRO.starts_with(&prefix);
    }
    if partial && char_len(&prefix) < CONTROL_PREFIX_LIMIT {
        return true;
    }
    CONTROL_LABELS.iter().all(|label| prefix.contains(label))
        && (partial || CONTROL_END.is_match(text))
}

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

pub(super) fn message_output_text(item: &Value) -> Option<String> {
    if item["type"] != "message" || item["role"] != "assistant" {
        return None;
    }
    if let Some(text) = item["content"].as_str() {
        return Some(text.to_owned());
    }
    let content = item["content"].as_array()?;
    if content.len() != 1 {
        return None;
    }
    let part = &content[0];
    if part["type"] == "output_text"
        && part["text"].is_string()
        && !python_truthy(&part["annotations"])
        && !python_truthy(&part["logprobs"])
    {
        return part["text"].as_str().map(str::to_owned);
    }
    None
}

fn progress_text(item: &Value) -> Option<String> {
    let phase = item.get("phase");
    if phase.is_some_and(|value| !value.is_null())
        && phase.and_then(Value::as_str) != Some("commentary")
    {
        return None;
    }
    message_output_text(item)
}

fn message_has_visible_content(item: &Value) -> bool {
    match &item["content"] {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(parts) => {
            for part in parts {
                if !part.is_object() || part["type"] != "output_text" {
                    return true;
                }
                if part["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
                {
                    return true;
                }
                if python_truthy(&part["annotations"]) || python_truthy(&part["logprobs"]) {
                    return true;
                }
            }
            false
        }
        _ => python_truthy(&item["content"]),
    }
}

fn client_call_id(item: &Value) -> Option<&str> {
    if !matches!(
        item["type"].as_str(),
        Some("function_call" | "custom_tool_call")
    ) {
        return None;
    }
    let name = item["name"].as_str().filter(|value| !value.is_empty())?;
    let call_id = item["call_id"].as_str().filter(|value| !value.is_empty())?;
    let _ = name;
    Some(call_id)
}

fn unphased_text(item: &Value) -> Option<String> {
    if item.get("phase").is_some_and(|phase| !phase.is_null()) {
        return None;
    }
    message_output_text(item)
}

pub(super) fn without_replayed_control_transcripts(items: &[Value]) -> Option<Vec<Value>> {
    let mut results: HashMap<&str, usize> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        if matches!(
            item["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        ) && let Some(call_id) = item["call_id"].as_str()
        {
            results.insert(call_id, index);
        }
    }
    let mut removed = HashSet::new();
    for index in 0..items.len().saturating_sub(1) {
        let (item, following) = (&items[index], &items[index + 1]);
        if !item.is_object() || !following.is_object() {
            continue;
        }
        let Some(call_id) = client_call_id(following) else {
            continue;
        };
        let Some(result_index) = results.get(call_id).copied() else {
            continue;
        };
        if result_index <= index + 1 {
            continue;
        }
        if let Some(text) = unphased_text(item)
            && control_transcript(&text, false, true)
        {
            removed.insert(index);
            continue;
        }
        if let Some(progress) = progress_text(item)
            && leaked_planning_text(&progress, false)
        {
            removed.insert(index);
        }
    }
    if removed.is_empty() {
        None
    } else {
        Some(
            items
                .iter()
                .enumerate()
                .filter(|(index, _)| !removed.contains(index))
                .map(|(_, item)| item.clone())
                .collect(),
        )
    }
}

pub(super) fn remove_replayed_control_transcripts(body: &mut Value) -> Option<usize> {
    let Some(items) = body["input"].as_array() else {
        return None;
    };
    let removed = items.len();
    let Some(kept) = without_replayed_control_transcripts(items) else {
        return None;
    };
    let removed = removed.saturating_sub(kept.len());
    body["input"] = Value::Array(kept);
    Some(removed)
}

fn output_index(value: &Value) -> Option<i128> {
    let number = value.get("output_index")?.as_number()?;
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
}

fn integer_json(value: i128) -> Value {
    if let Ok(value) = i64::try_from(value) {
        value.into()
    } else if let Ok(value) = u64::try_from(value) {
        value.into()
    } else {
        value.to_string().into()
    }
}

fn is_terminal(kind: &str) -> bool {
    matches!(
        kind,
        "response.completed" | "response.incomplete" | "response.failed" | "error"
    )
}

struct HeldMessage {
    id: String,
    pending: Vec<Value>,
    parts: HashMap<i128, TextPart>,
    open: bool,
    control_probe: Option<String>,
    planning_probe: Option<String>,
    check_fused_receipt: bool,
    index: Option<i128>,
}

impl HeldMessage {
    fn part(&mut self, event: &Value) -> &mut TextPart {
        let key = event
            .get("content_index")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i128;
        self.parts.entry(key).or_default()
    }

    fn hold_control_prefix(&mut self, delta: &str) -> bool {
        let mut held = false;
        if let Some(control_probe) = self.control_probe.as_mut() {
            control_probe.push_str(delta);
            held = control_transcript(control_probe, true, self.check_fused_receipt);
        }
        if let Some(planning_probe) = self.planning_probe.as_mut() {
            planning_probe.push_str(delta);
            held = held || leaked_planning_text(planning_probe, true);
        }
        held
    }

    fn holds_control_text(&self, text: &str) -> bool {
        (self.control_probe.is_some() && control_transcript(text, false, self.check_fused_receipt))
            || (self.planning_probe.is_some() && leaked_planning_text(text, false))
    }
}

#[derive(Default)]
struct TextPart {
    received: Vec<String>,
    visible: Vec<String>,
    text: Option<String>,
}

impl TextPart {
    fn consume(&mut self, text: &str, scanner: &mut TranscriptText) -> String {
        self.received.push(text.to_owned());
        let visible = scanner.consume(text);
        self.visible.push(visible.clone());
        visible
    }

    fn finish(&mut self, text: &str, scanner: &mut TranscriptText) -> (String, String) {
        if let Some(existing) = &self.text {
            return (existing.clone(), String::new());
        }
        let seen_delta = !self.received.is_empty();
        let received = self.received.concat();
        let suffix = if text.starts_with(&received) {
            self.consume(&text[received.len()..], scanner)
        } else {
            String::new()
        };
        let tail = scanner.finish_part();
        let mut visible = self.visible.concat();
        visible.push_str(&tail);
        let result = if text.starts_with(&received) || visible != received {
            visible.clone()
        } else {
            text.to_owned()
        };
        self.text = Some(result.clone());
        let tail_out = if seen_delta {
            format!("{suffix}{tail}")
        } else {
            String::new()
        };
        (result, tail_out)
    }
}

struct TranscriptText {
    results: usize,
    in_result: bool,
    after_label: bool,
    at_start: bool,
    pending: String,
    fence: String,
}

impl TranscriptText {
    fn new() -> Self {
        Self {
            results: 0,
            in_result: false,
            after_label: false,
            at_start: true,
            pending: String::new(),
            fence: String::new(),
        }
    }

    fn body(&mut self, line: &str) -> String {
        if !line.is_empty() {
            self.at_start = line.ends_with('\n');
        }
        if self.in_result {
            String::new()
        } else {
            line.to_owned()
        }
    }

    fn line(&mut self, piece: &str, final_: bool) -> String {
        let mut piece_ref = piece;
        if self.after_label {
            piece_ref = piece.trim_start_matches([' ', '\t', '\r']);
            if piece_ref.is_empty() {
                return String::new();
            }
            self.after_label = false;
            if piece_ref == "\n" {
                return String::new();
            }
            self.at_start = false;
        }
        if !self.at_start {
            return self.body(piece_ref);
        }
        let line = format!("{}{}", self.pending, piece_ref);
        self.pending.clear();
        let probe = line.trim_start_matches(' ');
        if char_len(&line) - char_len(probe) > 3 {
            return self.body(&line);
        }
        if !self.in_result
            && (probe.starts_with("\u{60}\u{60}\u{60}")
                || probe.starts_with("~~~")
                || matches!(probe, "\u{60}" | "\u{60}\u{60}" | "~" | "~~"))
        {
            if !final_ && !line.ends_with('\n') && char_len(&line) <= 256 {
                self.pending = line;
                return String::new();
            }
            self.fence = fence_after(&self.fence, probe);
            return self.body(&line);
        }
        if !self.fence.is_empty() {
            return self.body(&line);
        }
        if TOOL_LABEL.is_match(probe) {
            self.results += 1;
            self.in_result = true;
            return self.body(&line);
        }
        if self.results > 0 && probe.starts_with(ASSISTANT_LABEL) {
            self.in_result = false;
            self.after_label = true;
            return self.line(&probe[ASSISTANT_LABEL.len()..], final_);
        }
        if !final_
            && !line.ends_with('\n')
            && (TOOL_PREFIX.starts_with(probe)
                || (probe.starts_with(TOOL_PREFIX)
                    && TOOL_LABEL_PREFIX.is_match(&probe[TOOL_PREFIX.len()..]))
                || (self.results > 0 && ASSISTANT_LABEL.starts_with(probe)))
        {
            self.pending = line;
            return String::new();
        }
        self.body(&line)
    }

    fn consume(&mut self, text: &str) -> String {
        let lines: Vec<&str> = text.split('\n').collect();
        let mut output = String::new();
        for line in &lines[..lines.len() - 1] {
            let mut piece = (*line).to_owned();
            piece.push('\n');
            output.push_str(&self.line(&piece, false));
        }
        output.push_str(&self.line(lines[lines.len() - 1], false));
        output
    }

    fn finish_part(&mut self) -> String {
        let suffix = if !self.pending.is_empty() && !self.in_result {
            self.line("", true)
        } else {
            String::new()
        };
        self.at_start = true;
        suffix
    }

    fn tool_boundary(&mut self) {
        self.in_result = false;
        self.after_label = false;
        self.at_start = true;
        self.pending.clear();
        self.fence.clear();
    }
}

pub(super) fn has_simulated_tool_result(text: &str) -> bool {
    if !text.contains(TOOL_PREFIX) {
        return false;
    }
    let mut scanner = TranscriptText::new();
    scanner.consume(text);
    scanner.results > 0
}

fn clean_text_part(
    part: &Value,
    state: &mut TextPart,
    scanner: &mut TranscriptText,
) -> (Value, String) {
    if !part.is_object() || part["type"] != "output_text" || !part["text"].is_string() {
        return (part.clone(), String::new());
    }
    let text = part["text"].as_str().unwrap();
    let (visible, tail) = state.finish(text, scanner);
    if visible == text {
        return (part.clone(), tail);
    }
    let mut clean = part.clone();
    clean["text"] = Value::String(visible);
    clean["annotations"] = Value::Array(Vec::new());
    if let Some(object) = clean.as_object_mut() {
        object.remove("logprobs");
    }
    (clean, tail)
}

fn text_tail_value(event: &Value, item_id: &str, delta: &str, content_index: i128) -> Value {
    serde_json::json!({
        "type": "response.output_text.delta",
        "item_id": item_id,
        "output_index": event.get("output_index").cloned().unwrap_or(Value::Null),
        "content_index": integer_json(content_index),
        "delta": delta,
    })
}

pub(super) struct TranscriptStream {
    check_fused_receipt: bool,
    scanner: TranscriptText,
    messages: Vec<HeldMessage>,
    edits: HashMap<String, Option<Value>>,
    removed_indices: Vec<i128>,
    removed_ids: HashSet<String>,
    control_candidate: Option<(i128, HeldMessage)>,
    control_messages: usize,
}

impl TranscriptStream {
    pub(super) fn new(check_fused_receipt: bool) -> Self {
        Self {
            check_fused_receipt,
            scanner: TranscriptText::new(),
            messages: Vec::new(),
            edits: HashMap::new(),
            removed_indices: Vec::new(),
            removed_ids: HashSet::new(),
            control_candidate: None,
            control_messages: 0,
        }
    }

    pub(super) fn for_replay(replay: &Value) -> Option<bool> {
        let items = replay.as_array()?;
        let mut check_fused_receipt = true;
        for item in items.iter().rev() {
            if !item.is_object() {
                continue;
            }
            if matches!(
                item["type"].as_str(),
                Some("function_call_output" | "custom_tool_call_output")
            ) {
                return Some(check_fused_receipt);
            }
            if item["role"] == "user" {
                check_fused_receipt = false;
            }
        }
        None
    }

    fn release(&self, mut value: Value) -> Value {
        if let Some(index) = output_index(&value) {
            let shift = self
                .removed_indices
                .iter()
                .filter(|removed| **removed < index)
                .count();
            if shift > 0 {
                value["output_index"] = integer_json(index - shift as i128);
            }
        }
        value
    }

    fn remove(&mut self, index: i128, item_id: &str) {
        self.edits.insert(item_id.to_owned(), None);
        self.removed_indices.push(index);
        self.removed_indices.sort_unstable();
    }

    fn open_message(&mut self, position: usize) -> Vec<Value> {
        self.messages[position].open = true;
        self.messages[position].control_probe = None;
        self.messages[position].planning_probe = None;
        let frames = std::mem::take(&mut self.messages[position].pending);
        frames
            .into_iter()
            .map(|frame| self.release(frame))
            .collect()
    }

    fn flush_partial(&mut self, out: &mut Vec<Value>) {
        for position in 0..self.messages.len() {
            if !self.messages[position].pending.is_empty() {
                out.extend(self.open_message(position));
            }
        }
    }

    fn settle_control(&mut self, event: &Value, out: &mut Vec<Value>) {
        let Some((index, message)) = self.control_candidate.take() else {
            return;
        };
        let kind = event["type"].as_str().unwrap_or_default();
        if matches!(
            kind,
            "response.output_item.added" | "response.output_item.done"
        ) && output_index(event) == Some(index + 1)
            && client_call_id(&event["item"]).is_some()
        {
            self.remove(index, &message.id);
            self.control_messages += 1;
        } else {
            for frame in message.pending {
                out.push(self.release(frame));
            }
        }
    }

    fn drop_leaked_planning_before_interleaved_call(&mut self, event: &Value) {
        if event["type"] != "response.output_item.added" || client_call_id(&event["item"]).is_none()
        {
            return;
        }
        let Some(call_index) = output_index(event) else {
            return;
        };
        let mut to_remove = Vec::new();
        for (position, message) in self.messages.iter().enumerate() {
            if message.pending.is_empty() {
                continue;
            }
            let Some(probe) = message
                .planning_probe
                .as_deref()
                .filter(|probe| !probe.is_empty())
            else {
                continue;
            };
            if !leaked_planning_text(probe, false) {
                continue;
            }
            let index = message
                .pending
                .first()
                .and_then(output_index)
                .or(message.index);
            if index.is_some_and(|index| index < call_index) {
                to_remove.push(position);
            }
        }
        for position in to_remove.into_iter().rev() {
            let message = self.messages.remove(position);
            if let Some(index) = message
                .index
                .or_else(|| message.pending.first().and_then(output_index))
            {
                self.remove(index, &message.id);
                self.removed_ids.insert(message.id);
                self.control_messages += 1;
            }
        }
    }

    fn terminal_cleanup(&self, value: &mut Value) -> bool {
        if self.edits.is_empty() {
            return false;
        }
        let Some(response) = value.get_mut("response").and_then(Value::as_object_mut) else {
            return false;
        };
        let Some(output) = response.get("output").and_then(Value::as_array) else {
            return false;
        };
        let mut clean = Vec::new();
        for item in output {
            let item_id = item.get("id").and_then(Value::as_str);
            let Some(item_id) = item_id else {
                clean.push(item.clone());
                continue;
            };
            if let Some(edit) = self.edits.get(item_id) {
                if let Some(edit) = edit {
                    let mut replacement = item.clone();
                    replacement["content"] = edit["content"].clone();
                    clean.push(replacement);
                }
            } else {
                clean.push(item.clone());
            }
        }
        response.insert("output".into(), Value::Array(clean.clone()));
        if response.get("output_text").is_some_and(Value::is_string) {
            let mut text = String::new();
            for item in &clean {
                if item["type"] != "message" {
                    continue;
                }
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        if part["type"] == "output_text"
                            && let Some(value) = part["text"].as_str()
                        {
                            text.push_str(value);
                        }
                    }
                }
            }
            response.insert("output_text".into(), Value::String(text));
        }
        true
    }

    pub(super) fn feed(&mut self, mut value: Value) -> Vec<Value> {
        let kind = value["type"].as_str().unwrap_or_default().to_owned();
        let item = value.get("item").cloned().unwrap_or(Value::Null);
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| value.get("item_id").and_then(Value::as_str));
        if kind == "response.metadata" && value.get("sequence_number").is_none_or(Value::is_null) {
            return vec![self.release(value)];
        }
        if let Some(id) = item_id
            && self.removed_ids.contains(id)
        {
            return Vec::new();
        }

        let mut out = Vec::new();
        self.settle_control(&value, &mut out);
        if kind == "response.output_item.added" {
            self.drop_leaked_planning_before_interleaved_call(&value);
        }
        if kind == "response.output_item.added" || is_terminal(&kind) {
            self.flush_partial(&mut out);
        }

        if kind == "response.output_item.added"
            && matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
        {
            self.scanner.tool_boundary();
        }

        if matches!(
            kind.as_str(),
            "response.output_item.added" | "response.output_item.done"
        ) && let Some(id) = item_id
            && item.get("type").and_then(Value::as_str) == Some("message")
            && item.get("role").and_then(Value::as_str) == Some("assistant")
        {
            if !self.messages.iter().any(|message| message.id == id) {
                self.messages.push(HeldMessage {
                    id: id.to_owned(),
                    pending: Vec::new(),
                    parts: HashMap::new(),
                    open: false,
                    control_probe: Some(String::new()),
                    planning_probe: Some(String::new()),
                    check_fused_receipt: self.check_fused_receipt,
                    index: output_index(&value),
                });
            }
            let position = self
                .messages
                .iter()
                .position(|message| message.id == id)
                .unwrap();
            let phase = item.get("phase");
            let phase_none = phase.is_none() || phase.is_some_and(Value::is_null);
            if !phase_none {
                self.messages[position].control_probe = None;
            }
            if !phase_none && phase.and_then(Value::as_str) != Some("commentary") {
                self.messages[position].planning_probe = None;
            }
            if kind == "response.output_item.added" && !message_has_visible_content(&item) {
                self.messages[position].pending.push(value);
                return out;
            }
        }

        let message_position =
            item_id.and_then(|id| self.messages.iter().position(|message| message.id == id));
        if let Some(position) = message_position {
            if kind == "response.output_text.delta"
                && let Some(delta) = value["delta"].as_str().map(str::to_owned)
            {
                let visible = {
                    let scanner = &mut self.scanner;
                    let message = &mut self.messages[position];
                    message.part(&value).consume(&delta, scanner)
                };
                if visible.is_empty() {
                    return out;
                }
                let frame = if visible != delta {
                    let mut edited = value.clone();
                    edited["delta"] = Value::String(visible.clone());
                    if let Some(object) = edited.as_object_mut() {
                        object.remove("logprobs");
                    }
                    edited
                } else {
                    value.clone()
                };
                let hold = self.messages[position].hold_control_prefix(&visible);
                if !hold && !visible.trim().is_empty() {
                    out.extend(self.open_message(position));
                }
                if self.messages[position].open {
                    out.push(self.release(frame));
                } else {
                    self.messages[position].pending.push(frame);
                }
                return out;
            }
            if kind == "response.output_text.done"
                && let Some(text) = value["text"].as_str().map(str::to_owned)
            {
                let (visible, tail) = {
                    let scanner = &mut self.scanner;
                    let message = &mut self.messages[position];
                    message.part(&value).finish(&text, scanner)
                };
                let mut frame = value.clone();
                if visible != text {
                    frame["text"] = Value::String(visible.clone());
                    if let Some(object) = frame.as_object_mut() {
                        object.remove("logprobs");
                    }
                }
                if !visible.trim().is_empty()
                    && !self.messages[position].holds_control_text(&visible)
                {
                    out.extend(self.open_message(position));
                }
                if !tail.is_empty()
                    && (self.messages[position].open
                        || self.messages[position].control_probe.is_some()
                        || self.messages[position].planning_probe.is_some())
                {
                    let content_index = value
                        .get("content_index")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i128;
                    let tail_value =
                        text_tail_value(&value, item_id.unwrap(), &tail, content_index);
                    if self.messages[position].open {
                        out.push(self.release(tail_value));
                    } else {
                        self.messages[position].pending.push(tail_value);
                    }
                }
                if self.messages[position].open {
                    out.push(self.release(frame));
                } else {
                    self.messages[position].pending.push(frame);
                }
                return out;
            }
            if kind == "response.content_part.done"
                && value["part"].is_object()
                && value["part"]["type"] == "output_text"
            {
                let (clean, tail) = {
                    let scanner = &mut self.scanner;
                    let message = &mut self.messages[position];
                    clean_text_part(&value["part"], message.part(&value), scanner)
                };
                let mut frame = value.clone();
                if clean != value["part"] {
                    frame["part"] = clean.clone();
                }
                let text = clean["text"].as_str().unwrap_or_default().to_owned();
                if !text.trim().is_empty() && !self.messages[position].holds_control_text(&text) {
                    out.extend(self.open_message(position));
                }
                if !tail.is_empty()
                    && (self.messages[position].open
                        || self.messages[position].control_probe.is_some()
                        || self.messages[position].planning_probe.is_some())
                {
                    let content_index = value
                        .get("content_index")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i128;
                    let tail_value =
                        text_tail_value(&value, item_id.unwrap(), &tail, content_index);
                    if self.messages[position].open {
                        out.push(self.release(tail_value));
                    } else {
                        self.messages[position].pending.push(tail_value);
                    }
                }
                if self.messages[position].open {
                    out.push(self.release(frame));
                } else {
                    self.messages[position].pending.push(frame);
                }
                return out;
            }
            if kind == "response.output_item.done" {
                let mut edited: Option<Value> = None;
                if let Some(content) = item.get("content").and_then(Value::as_array) {
                    let mut parts = Vec::new();
                    for (index, part) in content.iter().enumerate() {
                        let (clean, tail) = {
                            let scanner = &mut self.scanner;
                            let message = &mut self.messages[position];
                            let state = message.parts.entry(index as i128).or_default();
                            clean_text_part(part, state, scanner)
                        };
                        parts.push(clean);
                        if !tail.is_empty() {
                            let tail_value =
                                text_tail_value(&value, item_id.unwrap(), &tail, index as i128);
                            if self.messages[position].open {
                                out.push(self.release(tail_value));
                            } else {
                                self.messages[position].pending.push(tail_value);
                            }
                        }
                    }
                    let index = output_index(&value);
                    if parts != *content {
                        if !self.messages[position].open
                            && let Some(index) = index
                            && parts.iter().all(|part| {
                                part.is_object()
                                    && part["type"] == "output_text"
                                    && part["text"].as_str().unwrap_or_default().trim().is_empty()
                            })
                        {
                            self.remove(index, item_id.unwrap());
                            self.messages.remove(position);
                            return out;
                        }
                        let mut clean_item = item.clone();
                        clean_item["content"] = Value::Array(parts.clone());
                        self.edits
                            .insert(item_id.unwrap().to_owned(), Some(clean_item.clone()));
                        let mut changed_event = value.clone();
                        changed_event["item"] = clean_item;
                        edited = Some(changed_event);
                    }
                    if !self.messages[position].open
                        && index.is_some()
                        && progress_text(&item).is_some()
                    {
                        let text = parts
                            .first()
                            .and_then(|part| part["text"].as_str())
                            .unwrap_or_default()
                            .to_owned();
                        if self.messages[position].holds_control_text(&text) {
                            let mut message = self.messages.remove(position);
                            let frame = edited.clone().unwrap_or_else(|| value.clone());
                            message.pending.push(frame);
                            self.control_candidate = Some((index.unwrap(), message));
                            return out;
                        }
                    }
                }
                let mut message = self.messages.remove(position);
                for frame in message.pending.drain(..) {
                    out.push(self.release(frame));
                }
                message.open = true;
                message.control_probe = None;
                message.planning_probe = None;
                out.push(self.release(edited.unwrap_or(value)));
                return out;
            }
            let pass = matches!(
                kind.as_str(),
                "response.content_part.added" | "response.output_text.annotation.added"
            ) && (kind.ends_with("annotation.added")
                || (value["part"].is_object() && value["part"]["type"] == "output_text"));
            if !pass {
                out.extend(self.open_message(position));
            }
            if self.messages[position].open {
                out.push(self.release(value));
            } else {
                self.messages[position].pending.push(value);
            }
            return out;
        }

        if is_terminal(&kind) && value.get("response").is_some_and(Value::is_object) {
            self.terminal_cleanup(&mut value);
        }
        out.push(self.release(value));
        out
    }

    pub(super) fn finish(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        self.settle_control(&Value::Null, &mut out);
        self.flush_partial(&mut out);
        out
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn leaked_planning_openers_match_live_messages() {
        for text in [
            "User had Google tabs already. We can use their existing Google search tab.",
            "  The user's added requirement likely refers to Finder's file list",
            "Let me look at the documents names and what antigravity state exists.",
            "Now let me quantify before and decide the concrete deletion list.",
            "Let's inspect original config generation and actual local config.",
            "Need inspect config `extra_headers` sources.",
            "Now I need to simplify the awkward opaque_document_tokens function.",
            "We need the trial's Grade>=3 numbers before answering.",
            "OK, let me check what the response item looks like.",
            "The tool output shows the upload API. I need to upload my two local files: target_face.png and source_clip.mp4. I can use the 888API key from config (api_key for the 888api provider). I must keep it in memory and not print it.\n\nLet me first look at the source clip to see what it looks like, and check the config for the 888api key field.\n\nPlan:\n1. View source_clip contact sheet.\n2. Upload target_face.png and source_clip.mp4 to the reference-upload endpoints.\n3. Submit the edit test to the local gateway.\n",
        ] {
            assert!(leaked_planning_text(text, false), "{text}");
        }
        for text in [
            "我会先核对 NCT05803018 对应的药物、瘤种和临床阶段。",
            "I'll start by inspecting the current routes.rs public-model inspector.",
            "The live Antigravity bridge confirms the root cause.",
            "We’ve added four more behaviors from the original streaming suite.",
            "Now Yarn succeeded with Node 22, but verifyVendor failed.",
            "User-facing text should keep its Markdown.",
            "The tool output shows three failures in the parser.",
            "The tool output shows the upload API. I need to upload the clip.",
            "The output shows the build is green.",
            "The docs say the endpoint needs a bearer token.",
            "Tool output shows the upload API is ready.",
            "The output shows the upload endpoint.",
            "The output from the worker is ready.",
            "The docs say the upload API is ready.",
            "The docs show the upload API.",
            "The output includes the upload endpoint.",
            "The docs list the upload API.",
            "The output includes I need it once.",
            "## User request\n\nUse the local workflow and investigate the trial.",
            "他说 \"Let me check\" 只是引用，这句话不是计划草稿。",
        ] {
            assert!(!leaked_planning_text(text, false), "{text}");
        }
    }

    #[test]
    fn leaked_planning_prefix_holds_only_while_it_can_still_become_one() {
        for text in [
            "L",
            "Let m",
            "Now l",
            "The u",
            "User ha",
            "Need ins",
            "OK, let",
            "The tool out",
            "Tool out",
            "The output sh",
            "The docs sa",
        ] {
            assert!(leaked_planning_text(text, true), "{text}");
        }
        for text in [
            "Let it",
            "The live",
            "I'll st",
            "Now Yarn",
            "User-facing",
            "Needle",
            "The output i",
            "The docs l",
        ] {
            assert!(!leaked_planning_text(text, true), "{text}");
        }
    }

    #[test]
    fn replayed_leaked_progress_is_removed_but_other_commentary_stays() {
        let leaked = json!({"id":"m1","type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"User had Google tabs already. We can use their existing Google search tab."}]});
        let call =
            json!({"type":"function_call","name":"exec","call_id":"call_exec","arguments":"{}"});
        let output = json!({"type":"function_call_output","call_id":"call_exec","output":"ok"});
        let progress = json!({"id":"m2","type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"已确认 NCT 登记页没有分级数据，继续查论文。"}]});
        let items = vec![
            leaked.clone(),
            call.clone(),
            output.clone(),
            leaked,
            call.clone(),
            output.clone(),
            progress,
            call,
            output,
        ];
        let kept = without_replayed_control_transcripts(&items).unwrap();
        assert_eq!(kept.len(), items.len() - 2);
    }
}
