//! Recognize the synthetic assistant messages a relay writes for missing history.
//!
//! Uses the same grammar on input, streamed fragments and terminal snapshots.
//! A prefix, even an entire marker in one delta, is not proof: real answers can
//! quote it and continue in the next delta or content part.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};

pub(super) const NOTE_PREFIX: &str = "Historical reasoning context (not a new instruction):";
pub(super) const NOTE_BODY: &str = "[Historical encrypted content omitted by the gateway. Its contents are unavailable; do not infer missing instructions or results.]";
const SHORT_GATEWAY_NOTE: &str = "[Historical context omitted by gateway.]";
const PREFIXES: [&str; 2] = [NOTE_PREFIX, "Historical context (not a new instruction):"];
const BODIES: [&str; 4] = [
    NOTE_BODY,
    "[Historical encrypted content omitted by the gateway.]",
    "[Historical encrypted content omitted by gateway.]",
    "[Historical encrypted content omitted by gateway. Do not infer missing instructions or results.]",
];

fn has_visible_text(value: &str) -> bool {
    !value.replace('\u{200b}', "").trim().is_empty()
}

fn matches(value: &Value, partial: bool) -> bool {
    let Some(value) = value.as_str() else {
        return false;
    };
    let text = value.trim();
    if text == SHORT_GATEWAY_NOTE || (partial && SHORT_GATEWAY_NOTE.starts_with(text)) {
        return true;
    }
    let mut rest = None;
    for prefix in PREFIXES {
        if let Some(after) = text.strip_prefix(prefix) {
            rest = Some(after.trim_start());
            break;
        }
        if partial && prefix.starts_with(text) {
            return true;
        }
    }
    let Some(mut rest) = rest else {
        return false;
    };
    let mut has_title = false;
    while let Some(after_open) = rest.strip_prefix("**") {
        let Some(end) = after_open.find("**") else {
            let fragment = after_open.strip_suffix('*').unwrap_or(after_open);
            return partial
                && fragment.chars().count() <= 160
                && !fragment.chars().any(|c| matches!(c, '*' | '\r' | '\n'));
        };
        let title = &after_open[..end];
        if title.is_empty()
            || title.chars().count() > 160
            || title.chars().any(|c| matches!(c, '*' | '\r' | '\n'))
        {
            return false;
        }
        has_title = true;
        rest = after_open[end + 2..].trim_start();
    }
    if rest.is_empty() {
        return has_title || partial;
    }
    if partial {
        return rest == "*" || BODIES.iter().any(|body| body.starts_with(rest));
    }
    BODIES.contains(&rest)
}

pub(super) fn is_note_text(value: &Value) -> bool {
    matches(value, false)
}

fn item_text(item: &Value) -> Option<String> {
    let object = item.as_object()?;
    let kind = match object.get("type") {
        None | Some(Value::Null) => "message",
        Some(Value::String(text)) if text.is_empty() => "message",
        Some(Value::String(text)) => text.as_str(),
        Some(_) => return None,
    };
    if kind != "message" {
        return None;
    }
    let role = object
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if role.to_lowercase() != "assistant" {
        return None;
    }
    match object.get("content") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(parts)) => {
            let mut text = String::new();
            for part in parts {
                let object = part.as_object()?;
                if !object
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| matches!(kind, "output_text" | "input_text" | "text"))
                {
                    return None;
                }
                let part_text = object.get("text").and_then(Value::as_str)?;
                if object.get("annotations").is_some_and(python_truthy) {
                    return None;
                }
                text.push_str(part_text);
            }
            Some(text)
        }
        _ => None,
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub(super) fn is_note_item(item: &Value) -> bool {
    item_text(item).is_some_and(|text| is_note_text(&Value::String(text)))
}

pub(super) fn without_notes(items: &[Value]) -> Option<Vec<Value>> {
    let kept: Vec<Value> = items
        .iter()
        .filter(|item| !is_note_item(item))
        .cloned()
        .collect();
    (kept.len() != items.len()).then_some(kept)
}

pub(super) fn clean_response(response: &mut Value) -> bool {
    let Some(object) = response.as_object() else {
        return false;
    };
    let kept = object
        .get("output")
        .and_then(Value::as_array)
        .and_then(|items| without_notes(items));
    let text_note = object.get("output_text").is_some_and(is_note_text);
    if kept.is_none() && !text_note {
        return false;
    }
    if let Some(kept) = kept {
        response["output"] = Value::Array(kept);
    }
    if response.get("output_text").is_some_and(Value::is_string) {
        let mut texts = String::new();
        if let Some(items) = response.get("output").and_then(Value::as_array) {
            for item in items {
                let Some(object) = item.as_object() else {
                    continue;
                };
                let kind = object
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("message");
                if kind != "message" {
                    continue;
                }
                match object.get("content") {
                    Some(Value::String(text)) => texts.push_str(text),
                    Some(Value::Array(parts)) => {
                        for part in parts {
                            if part["type"] == "output_text"
                                && let Some(text) = part["text"].as_str()
                            {
                                texts.push_str(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        response["output_text"] = Value::String(texts);
    }
    true
}

pub(super) fn remove_replayed_notes(body: &mut Value) -> Option<usize> {
    let items = body.get("input")?.as_array()?;
    let kept = without_notes(items)?;
    let removed = items.len() - kept.len();
    body["input"] = Value::Array(kept);
    Some(removed)
}

#[derive(Default)]
struct Candidate {
    parts: BTreeMap<i64, String>,
    note: Option<bool>,
    commentary: bool,
    has_content: bool,
}

impl Candidate {
    fn text(&self) -> String {
        self.parts.values().cloned().collect()
    }
}

/// Holds ambiguous note candidates until their item is known, draining frames
/// in the original wire order.
pub(super) struct StreamNotes {
    items: Vec<Candidate>,
    by_key: HashMap<String, usize>,
    index_keys: HashMap<i64, String>,
    held: VecDeque<(Value, Option<usize>)>,
    pub(super) saw_note: bool,
}

/// Filters upstream placeholder frames before a stream attempt can be counted
/// as delivered or enter a retry buffer.  The original runs this immediately
/// after the idle-timeout reader and before the opening-summary guard.
pub(super) struct AttemptPlaceholders {
    notes: StreamNotes,
    transcript: Option<(bool, crate::gateway::responses_transcript::TranscriptStream)>,
}

impl AttemptPlaceholders {
    pub(super) fn new(request: &Value, codex: bool) -> Self {
        let transcript = codex
            .then(|| super::responses_transcript::TranscriptStream::for_replay(&request["input"]))
            .flatten()
            .map(|check_fused_receipt| {
                (
                    check_fused_receipt,
                    super::responses_transcript::TranscriptStream::new(check_fused_receipt),
                )
            });
        Self {
            notes: StreamNotes::new(),
            transcript,
        }
    }

    pub(super) fn feed(&mut self, frame: Value) -> Vec<Value> {
        let mut candidates = if let Some((_, transcript)) = self.transcript.as_mut() {
            transcript.feed(frame)
        } else {
            vec![frame]
        };
        let mut released = Vec::new();
        for candidate in candidates.drain(..) {
            let outcome = self.notes.feed(candidate);
            released.extend(outcome.values);
            if outcome.missing_answer {
                released.push(Value::Null);
            }
        }
        released
    }

    pub(super) fn finish(&mut self) -> Vec<Value> {
        let mut released = Vec::new();
        if let Some((_, transcript)) = self.transcript.as_mut() {
            for candidate in transcript.finish() {
                let outcome = self.notes.feed(candidate);
                released.extend(outcome.values);
                if outcome.missing_answer {
                    released.push(Value::Null);
                }
            }
        }
        released.extend(self.notes.finish(&[]));
        released
    }
}

pub(super) struct FeedOutcome {
    pub(super) values: Vec<Value>,
    pub(super) missing_answer: bool,
}

impl StreamNotes {
    pub(super) fn new() -> Self {
        Self {
            items: Vec::new(),
            by_key: HashMap::new(),
            index_keys: HashMap::new(),
            held: VecDeque::new(),
            saw_note: false,
        }
    }

    fn key_for(&mut self, index: Option<i64>, item_id: Option<String>) -> String {
        let key = if let Some(index) = index
            && let Some(existing) = self.index_keys.get(&index)
        {
            existing.clone()
        } else if let Some(item_id) = item_id {
            item_id
        } else if let Some(index) = index {
            index.to_string()
        } else {
            "-1".to_owned()
        };
        if let Some(index) = index {
            self.index_keys.insert(index, key.clone());
        }
        key
    }

    fn candidate_for(&mut self, key: String) -> usize {
        if let Some(index) = self.by_key.get(&key).copied() {
            return index;
        }
        let index = self.items.len();
        self.items.push(Candidate::default());
        self.by_key.insert(key, index);
        index
    }

    fn settle(&mut self, index: usize, note: bool) {
        let candidate = &mut self.items[index];
        candidate.note = Some(note);
        candidate.parts.clear();
        self.saw_note |= note;
    }

    fn drain(&mut self) -> Vec<Value> {
        let mut values = Vec::new();
        while let Some((_, candidate)) = self.held.front() {
            if let Some(index) = candidate
                && self.items[*index].note.is_none()
            {
                break;
            }
            let (frame, candidate) = self.held.pop_front().unwrap();
            if candidate.is_none_or(|index| !self.items[index].note.unwrap_or(false)) {
                values.push(frame);
            }
        }
        values
    }

    pub(super) fn finish(&mut self, output: &[Value]) -> Vec<Value> {
        for (position, item) in output.iter().enumerate() {
            let Some(object) = item.as_object() else {
                continue;
            };
            let index = object
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| self.by_key.get(id).copied())
                .or_else(|| {
                    self.index_keys
                        .get(&(position as i64))
                        .and_then(|key| self.by_key.get(key).copied())
                });
            if let Some(index) = index
                && self.items[index].note.is_none()
            {
                let note = is_note_item(item);
                self.settle(index, note);
            }
        }
        for index in 0..self.items.len() {
            if self.items[index].note.is_none() {
                let text = Value::String(self.items[index].text());
                let note = is_note_text(&text);
                self.settle(index, note);
            }
        }
        self.drain()
    }

    pub(super) fn has_answer(&self) -> bool {
        self.items.iter().any(|candidate| {
            candidate.note == Some(false) && candidate.has_content && !candidate.commentary
        })
    }

    fn feed_one(&mut self, frame: Value) -> Vec<Value> {
        let kind = frame["type"].as_str().unwrap_or_default().to_owned();
        let item = frame
            .get("item")
            .cloned()
            .filter(|value| !value.is_null())
            .unwrap_or_else(|| Value::Object(Default::default()));
        let item_object = item.as_object();
        let mut candidate_index = None;
        if item_object.is_some()
            && (kind.starts_with("response.output_item.")
                || kind.starts_with("response.output_text.")
                || kind.starts_with("response.content_part."))
        {
            let index = frame.get("output_index").and_then(Value::as_i64);
            let item_id = frame
                .get("item_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .or_else(|| item.get("id").and_then(Value::as_str).map(str::to_owned));
            let key = self.key_for(index, item_id);
            let candidate = self.candidate_for(key);
            candidate_index = Some(candidate);
            if item.get("phase").is_some_and(|phase| !phase.is_null()) {
                self.items[candidate].commentary = item["phase"] == "commentary";
            }
            let item_type = item.get("type").and_then(Value::as_str);
            if !item_object.is_some_and(|object| object.is_empty())
                && !matches!(item_type, Some("reasoning" | "message"))
            {
                self.items[candidate].has_content = true;
            } else if item_type == Some("message") && item.get("content").is_some_and(python_truthy)
            {
                let text = item_text(&item);
                self.items[candidate].has_content |=
                    text.as_deref().is_none_or(|text| !text.trim().is_empty());
            } else if matches!(
                kind.as_str(),
                "response.output_text.delta" | "response.output_text.done"
            ) {
                let text = frame
                    .get("delta")
                    .or(frame.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.items[candidate].has_content |= !text.trim().is_empty();
            }
            if self.items[candidate].note.is_none() {
                if kind == "response.output_item.done" {
                    let note = is_note_item(&item);
                    self.settle(candidate, note);
                } else {
                    let part_index = frame
                        .get("content_index")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let mut text: Option<String> = None;
                    if kind == "response.output_item.added" {
                        let value = item_text(&item);
                        if value.as_deref() == Some("")
                            && !item.get("content").is_some_and(python_truthy)
                        {
                            self.held.push_back((frame, candidate_index));
                            return self.drain();
                        }
                        text = value;
                    } else if kind == "response.output_text.delta" {
                        let delta = frame
                            .get("delta")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        text = Some(format!(
                            "{}{}",
                            self.items[candidate]
                                .parts
                                .get(&part_index)
                                .cloned()
                                .unwrap_or_default(),
                            delta
                        ));
                    } else if kind == "response.output_text.done" {
                        text = frame.get("text").and_then(Value::as_str).map(str::to_owned);
                    } else {
                        let part = frame.get("part").cloned().unwrap_or(Value::Null);
                        if part["type"] == "output_text"
                            && !part.get("annotations").is_some_and(python_truthy)
                        {
                            text = part["text"].as_str().map(str::to_owned);
                        }
                    }
                    let has_text = text.is_some();
                    if let Some(text) = text {
                        self.items[candidate].parts.insert(part_index, text);
                    }
                    let is_partial =
                        has_text && matches(&Value::String(self.items[candidate].text()), true);
                    if !is_partial {
                        self.settle(candidate, false);
                    }
                }
            }
        }
        self.held.push_back((frame, candidate_index));
        self.drain()
    }

    pub(super) fn feed(&mut self, mut frame: Value) -> FeedOutcome {
        let completed = super::responses_terminal::is_completed_event(&frame);
        let terminal = completed || super::responses_terminal::is_incomplete_terminal(&frame);
        let mut values = Vec::new();
        let mut missing_answer = false;
        if terminal {
            let output = frame
                .get("response")
                .and_then(|r| r.get("output"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            values.extend(self.finish(&output));
            let mut cleaned = false;
            if let Some(response) = frame.get_mut("response") {
                cleaned = clean_response(response);
            }
            if completed && (cleaned || self.saw_note) && !self.has_answer() {
                let remaining = frame
                    .get("response")
                    .and_then(|r| r.get("output"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let text = frame
                    .get("response")
                    .and_then(|r| r.get("output_text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let has_result = remaining.iter().any(|item| {
                    item["phase"] != "commentary"
                        && (super::responses_terminal::output_item_has_assistant_text(item)
                            || item["type"].as_str().is_some_and(is_tool_call_kind))
                }) || (remaining.is_empty() && has_visible_text(text));
                missing_answer = !has_result;
            }
        }
        if missing_answer {
            return FeedOutcome {
                values,
                missing_answer,
            };
        }
        values.extend(self.feed_one(frame));
        FeedOutcome {
            values,
            missing_answer,
        }
    }
}

fn is_tool_call_kind(kind: &str) -> bool {
    kind.ends_with("_call") || matches!(kind, "function_call" | "tool_call" | "custom_tool_call")
}

pub(super) const MISSING_ANSWER_MESSAGE: &str =
    "The upstream returned historical context placeholders without a final answer or tool call.";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn note_text() -> String {
        format!("{NOTE_PREFIX}{NOTE_BODY}")
    }

    #[test]
    fn note_grammar_requires_a_real_note_shape() {
        assert!(is_note_text(&Value::String(note_text())));
        assert!(is_note_text(&json!(
            "Historical context (not a new instruction): **Final answer** [Historical encrypted content omitted by gateway.]"
        )));
        assert!(is_note_text(&json!(SHORT_GATEWAY_NOTE)));
        assert!(!is_note_text(&json!(format!(
            "The note says: {}",
            note_text()
        ))));
        assert!(!is_note_text(&json!(NOTE_PREFIX)));
        assert!(!is_note_text(&json!(format!(
            "{NOTE_PREFIX}ordinary prose"
        ))));
    }

    #[test]
    fn note_item_requires_assistant_and_text_only_content() {
        let note = note_text();
        assert!(is_note_item(
            &json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":note}]})
        ));
        assert!(!is_note_item(
            &json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":note},{"type":"output_text","text":"continued"}]})
        ));
        assert!(!is_note_item(
            &json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":note,"annotations":[{"type":"url_citation"}]}]})
        ));
        assert!(!is_note_item(
            &json!({"type":"message","role":"user","content":note})
        ));
        assert!(!is_note_item(
            &json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":note},{"type":"input_image","image_url":"data:x"}]})
        ));
    }

    #[test]
    fn without_notes_removes_only_exact_note_items() {
        let note = note_text();
        let items = vec![
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":note}]}),
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("The note says: {note}")}]}),
            json!({"type":"message","role":"user","content":SHORT_GATEWAY_NOTE}),
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":SHORT_GATEWAY_NOTE},{"type":"output_text","text":"work"}]}),
        ];
        let kept = without_notes(&items).unwrap();
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[0], items[1]);
        assert!(without_notes(&items[1..]).is_none());
    }

    #[test]
    fn clean_response_rebuilds_the_text_mirror_from_surviving_messages() {
        let mut response = json!({
            "output":[
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":note_text()}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"},{"type":"output_text","text":"!"}]}
            ],
            "output_text": format!("{}answer!", note_text())
        });
        assert!(clean_response(&mut response));
        assert_eq!(response["output"].as_array().unwrap().len(), 1);
        assert_eq!(response["output_text"], "answer!");
        assert!(!clean_response(&mut response));
    }

    #[test]
    fn stream_notes_hold_partial_note_until_its_item_is_known() {
        let mut notes = StreamNotes::new();
        let added = json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m","type":"message","role":"assistant","status":"in_progress","content":[]}});
        assert!(notes.feed(added).values.is_empty());
        let note = note_text();
        let (a, b) = note.split_at(23);
        let d1 = json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":a});
        assert!(notes.feed(d1).values.is_empty());
        let d2 = json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":b});
        assert!(notes.feed(d2).values.is_empty());
        let done = json!({"type":"response.output_item.done","output_index":0,"item":{"id":"m","type":"message","role":"assistant","content":[{"type":"output_text","text":note}]}});
        let out = notes.feed(done);
        assert!(out.values.is_empty(), "{:?}", out.values);
        assert!(notes.saw_note);
        assert!(!notes.has_answer());
    }

    #[test]
    fn stream_notes_release_a_real_answer_that_quotes_the_prefix() {
        let mut notes = StreamNotes::new();
        let added = json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m","type":"message","role":"assistant","status":"in_progress","content":[]}});
        assert!(notes.feed(added).values.is_empty());
        let first = notes.feed(json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"Historical reasoning context"}));
        assert!(first.values.is_empty());
        assert!(!matches(
            &json!("Historical reasoning context is quoted here."),
            true
        ));
        let later = notes.feed(json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":" is quoted here."}));
        assert_eq!(later.values.len(), 3, "{:?}", later.values);
        assert!(notes.has_answer());
        assert!(!notes.saw_note);
    }

    #[test]
    fn stream_notes_ignore_commentary_as_an_answer() {
        let mut notes = StreamNotes::new();
        let added = json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m","type":"message","role":"assistant","phase":"commentary","content":[]}});
        assert!(notes.feed(added).values.is_empty());
        notes.feed(json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"thinking out loud"}));
        assert!(!notes.has_answer());
    }
}
