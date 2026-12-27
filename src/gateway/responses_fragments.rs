//! Port of the original `responses_fragments.py` stream rewriter.
//!
//! A relay may close one assistant item, repeat the same reasoning summary,
//! and then emit the next piece of text as another item.  Codex turns that
//! into separate bubbles.  The original rejoiner recognises this exact
//! shape and keeps one message open when it is provable.

use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

const ITEM_ADDED: &str = "response.output_item.added";
const ITEM_DONE: &str = "response.output_item.done";
const TEXT_DELTA: &str = "response.output_text.delta";
const TEXT_DONE: &str = "response.output_text.done";
const PART_ADDED: &str = "response.content_part.added";
const PART_DONE: &str = "response.content_part.done";
const MESSAGE_CLOSE: [&str; 3] = [TEXT_DONE, PART_DONE, ITEM_DONE];
const LOOKAHEAD_FRAMES: usize = 32;

fn field_is_missing_or_zero(value: &Value, field: &str) -> bool {
    match value.get(field) {
        None => true,
        Some(item) => is_python_zero(item),
    }
}

fn field_is_zero(value: &Value, field: &str) -> bool {
    value.get(field).is_some_and(is_python_zero)
}

fn is_python_zero(value: &Value) -> bool {
    value.as_f64().is_some_and(|number| number == 0.0) || value == &Value::Bool(false)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn missing_or_empty_list(value: Option<&Value>) -> bool {
    value.is_none_or(|item| item.is_null() || item.as_array().is_some_and(Vec::is_empty))
}

fn identity(event: &Value) -> Option<(i64, String)> {
    let index = event.get("output_index").and_then(Value::as_i64)?;
    let item = event.get("item");
    let item_id = match item {
        Some(item) if item.is_object() => item.get("id").and_then(Value::as_str),
        _ => event.get("item_id").and_then(Value::as_str),
    }?;
    (!item_id.is_empty()).then(|| (index, item_id.to_owned()))
}

fn only_fields(value: &Map<String, Value>, fields: &[&str]) -> bool {
    value.iter().all(|(key, field)| {
        fields.contains(&key.as_str())
            || field.is_null()
            || field.as_array().is_some_and(Vec::is_empty)
    })
}

fn part_text(part: Option<&Value>, kind: &str) -> Option<String> {
    let part = part?.as_object()?;
    if part.get("type")?.as_str()? != kind || !only_fields(part, &["type", "text"]) {
        return None;
    }
    part.get("text")?.as_str().map(str::to_owned)
}

fn one_part_text(parts: Option<&Value>, kind: &str) -> Option<String> {
    let parts = parts?.as_array()?;
    (parts.len() == 1)
        .then(|| part_text(parts.first(), kind))
        .flatten()
}

fn fold_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn summary_is_echo(text: &str, summary: &str, partial: bool) -> bool {
    let unit: Vec<char> = summary.chars().chain(std::iter::once(' ')).collect();
    if unit.is_empty() {
        return false;
    }
    let chars: Vec<char> = text.chars().collect();
    let copies = chars.len() / unit.len();
    let tail = chars.len() % unit.len();
    if !partial && tail != summary.chars().count() {
        return false;
    }
    chars
        .iter()
        .enumerate()
        .all(|(index, value)| *value == unit[index % unit.len()])
        && copies <= chars.len()
}

fn reasoning_text(item: &Value) -> Option<(String, Option<String>)> {
    let item = item.as_object()?;
    if item.get("type")?.as_str()? != "reasoning"
        || !item
            .get("status")
            .is_none_or(|status| status.is_null() || status.as_str() == Some("completed"))
        || !only_fields(item, &["id", "type", "status", "summary", "content"])
    {
        return None;
    }
    let text = one_part_text(item.get("summary"), "summary_text")?;
    let content = item.get("content");
    let raw = one_part_text(content, "reasoning_text");
    if !text.trim().is_empty() && (!truthy(content) || raw.is_some()) {
        Some((text, raw))
    } else {
        None
    }
}

fn reasoning_frame_matches(
    frame: &Value,
    expected: &(String, Option<String>),
    deltas: &mut [String; 2],
) -> bool {
    let Some(kind) = frame.get("type").and_then(Value::as_str) else {
        return false;
    };
    let (summary, raw) = expected;
    let words = fold_whitespace(summary);
    if kind == ITEM_DONE {
        let Some((candidate_summary, candidate_raw)) = frame.get("item").and_then(reasoning_text)
        else {
            return false;
        };
        let streamed_summary = fold_whitespace(&deltas[0]);
        return summary_is_echo(&fold_whitespace(&candidate_summary), &words, false)
            && (candidate_raw == *raw
                || (raw.as_deref() == Some(summary.as_str())
                    && candidate_raw.as_deref() == Some(candidate_summary.as_str())))
            && (streamed_summary.is_empty() || summary_is_echo(&streamed_summary, &words, false))
            && (deltas[1].is_empty() || candidate_raw.as_deref() == Some(deltas[1].as_str()));
    }
    let is_summary = kind.starts_with("response.reasoning_summary_");
    let channel = usize::from(!is_summary);
    let text = if is_summary {
        Some(words.as_str())
    } else {
        raw.as_deref()
    };
    let summary_channel = is_summary || raw.as_deref() == Some(summary.as_str());
    let index_field = if is_summary {
        "summary_index"
    } else {
        "content_index"
    };
    if !field_is_missing_or_zero(frame, index_field) {
        return false;
    }
    if matches!(
        kind,
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta"
    ) {
        let Some(delta) = frame.get("delta").and_then(Value::as_str) else {
            return false;
        };
        let Some(text) = text else {
            return false;
        };
        deltas[channel].push_str(delta);
        if summary_channel {
            return summary_is_echo(&fold_whitespace(&deltas[channel]), &words, true);
        }
        return text.starts_with(&deltas[channel]);
    }
    if matches!(
        kind,
        "response.reasoning_summary_text.done" | "response.reasoning_text.done"
    ) {
        let Some(mirror) = frame.get("text").and_then(Value::as_str) else {
            return false;
        };
        if summary_channel {
            return (is_summary && mirror.is_empty())
                || summary_is_echo(&fold_whitespace(mirror), &words, false);
        }
        return Some(mirror) == raw.as_deref();
    }
    if matches!(
        kind,
        PART_ADDED
            | PART_DONE
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
    ) {
        let Some(part) = part_text(
            frame.get("part"),
            if is_summary {
                "summary_text"
            } else {
                "reasoning_text"
            },
        ) else {
            return false;
        };
        if kind.ends_with(".added") {
            return if is_summary {
                fold_whitespace(&part).is_empty()
            } else {
                part.is_empty()
            };
        }
        return if summary_channel {
            summary_is_echo(&fold_whitespace(&part), &words, false)
        } else {
            Some(part.as_str()) == raw.as_deref()
        };
    }
    false
}

fn plain_message(item: &Value) -> bool {
    item.as_object().is_some_and(|item| {
        item.get("type").and_then(Value::as_str) == Some("message")
            && item.get("role").and_then(Value::as_str) == Some("assistant")
            && only_fields(item, &["id", "type", "role", "status", "content"])
    })
}

fn closed_text(frames: &[Value]) -> Option<String> {
    if frames.len() != MESSAGE_CLOSE.len()
        || !frames
            .iter()
            .zip(MESSAGE_CLOSE)
            .all(|(frame, kind)| frame.get("type").and_then(Value::as_str) == Some(kind))
    {
        return None;
    }
    let done = frames.last()?.get("item")?;
    if !plain_message(done) || done.get("status").and_then(Value::as_str) != Some("completed") {
        return None;
    }
    let text = one_part_text(done.get("content"), "output_text")?;
    if text.is_empty()
        || frames[0].get("text").and_then(Value::as_str) != Some(text.as_str())
        || part_text(frames[1].get("part"), "output_text").as_deref() != Some(text.as_str())
    {
        return None;
    }
    Some(text)
}

fn period_only(item: &Value) -> bool {
    let Some((summary, raw)) = reasoning_text(item) else {
        return false;
    };
    summary.trim() == "." && raw.is_none_or(|raw| raw.trim() == ".")
}

pub(super) struct Rejoiner {
    join_messages: bool,
    provisional: Vec<Value>,
    provisional_deltas: [String; 2],
    reason: Option<((i64, String), (String, Option<String>))>,
    anchor: Option<(i64, String)>,
    tail: Vec<Value>,
    parts: Vec<String>,
    echo: Vec<Value>,
    echo_deltas: [String; 2],
    fragment: Vec<Value>,
    removed_indices: Vec<i64>,
    aliases: HashMap<String, Option<String>>,
    joined_messages: HashMap<String, Value>,
}

impl Rejoiner {
    pub(super) fn new(join_messages: bool) -> Self {
        Self {
            join_messages,
            provisional: Vec::new(),
            provisional_deltas: [String::new(), String::new()],
            reason: None,
            anchor: None,
            tail: Vec::new(),
            parts: Vec::new(),
            echo: Vec::new(),
            echo_deltas: [String::new(), String::new()],
            fragment: Vec::new(),
            removed_indices: Vec::new(),
            aliases: HashMap::new(),
            joined_messages: HashMap::new(),
        }
    }

    pub(super) fn joined_count(&self) -> usize {
        self.aliases
            .values()
            .filter(|value| value.is_some())
            .count()
    }

    fn deliver(&self, mut frame: Value) -> Value {
        if let Some(index) = frame.get("output_index").and_then(Value::as_i64) {
            let shift = self
                .removed_indices
                .iter()
                .filter(|value| **value < index)
                .count() as i64;
            if shift > 0
                && let Some(object) = frame.as_object_mut()
            {
                object.insert("output_index".into(), Value::from(index - shift));
            }
        }
        let output = frame
            .get("response")
            .and_then(|response| response.get("output"))
            .and_then(Value::as_array)
            .cloned();
        if self.aliases.is_empty() || output.is_none() {
            return frame;
        }
        let output = output.unwrap();
        let mut rebuilt = Vec::new();
        let mut emitted = HashSet::new();
        for item in &output {
            let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                rebuilt.push(item.clone());
                continue;
            };
            let anchor_id = match self.aliases.get(item_id) {
                Some(value) => value.clone(),
                None => Some(item_id.to_owned()),
            };
            if let Some(anchor_id) = anchor_id {
                if let Some(joined) = self.joined_messages.get(&anchor_id) {
                    if emitted.insert(anchor_id) {
                        rebuilt.push(joined.clone());
                    }
                } else {
                    rebuilt.push(item.clone());
                }
            }
        }
        if rebuilt == output {
            return frame;
        }
        if let Some(response) = frame.get_mut("response").and_then(Value::as_object_mut) {
            response.insert("output".into(), Value::Array(rebuilt));
        }
        frame
    }

    fn commit(&mut self, frame: Value) -> Value {
        if self.join_messages && frame.get("type").and_then(Value::as_str) == Some(ITEM_DONE) {
            let identity = identity(&frame);
            let reason = frame.get("item").and_then(reasoning_text);
            self.reason = identity.zip(reason);
        }
        self.deliver(frame)
    }

    fn close_frame(&mut self, mut frame: Value, text: &str) -> Value {
        let (index, item_id) = self.anchor.clone().expect("anchor before close");
        if frame.get("type").and_then(Value::as_str) == Some(ITEM_DONE) {
            let mut joined = frame.get("item").cloned().unwrap_or_else(|| json!({}));
            joined["id"] = json!(item_id);
            if let Some(content) = joined.get_mut("content").and_then(Value::as_array_mut)
                && let Some(first) = content.first_mut()
            {
                first["text"] = json!(text);
            }
            self.joined_messages.insert(item_id.clone(), joined.clone());
            frame["output_index"] = json!(index);
            frame["item"] = joined;
            return frame;
        }
        frame["output_index"] = json!(index);
        frame["item_id"] = json!(item_id);
        if frame.get("type").and_then(Value::as_str) == Some(TEXT_DONE) {
            frame["text"] = json!(text);
        } else if let Some(part) = frame.get_mut("part").and_then(Value::as_object_mut) {
            part.insert("text".into(), json!(text));
        }
        frame
    }

    pub(super) fn flush(&mut self) -> Vec<Value> {
        let mut tail = std::mem::take(&mut self.tail);
        if self.parts.len() > 1 {
            let text = self.parts.concat();
            tail = tail
                .into_iter()
                .map(|frame| self.close_frame(frame, &text))
                .collect();
        }
        let echo = std::mem::take(&mut self.echo);
        let fragment = std::mem::take(&mut self.fragment);
        let provisional = std::mem::take(&mut self.provisional);
        let mut frames = Vec::new();
        for frame in tail
            .into_iter()
            .chain(echo)
            .chain(fragment)
            .chain(provisional)
        {
            frames.push(self.commit(frame));
        }
        self.anchor = None;
        self.parts.clear();
        self.echo_deltas = [String::new(), String::new()];
        frames
    }

    fn try_join(&mut self) -> Vec<Value> {
        let fragment = self.fragment.clone();
        if fragment.len() < 2 {
            return self.flush();
        }
        let tail = &fragment[fragment.len().saturating_sub(MESSAGE_CLOSE.len())..];
        let Some(text) = closed_text(tail) else {
            return self.flush();
        };
        let delta_end = fragment.len().saturating_sub(MESSAGE_CLOSE.len()).max(2);
        let deltas = &fragment[2..delta_end.min(fragment.len())];
        if fragment[1].get("type").and_then(Value::as_str) != Some(PART_ADDED)
            || part_text(fragment[1].get("part"), "output_text").as_deref() != Some("")
            || !deltas.iter().all(|frame| {
                frame.get("type").and_then(Value::as_str) == Some(TEXT_DELTA)
                    && frame.get("delta").and_then(Value::as_str).is_some()
            })
            || (!deltas.is_empty()
                && deltas
                    .iter()
                    .filter_map(|frame| frame.get("delta").and_then(Value::as_str))
                    .collect::<String>()
                    != text)
        {
            return self.flush();
        }
        let openings: Vec<Value> = if deltas.is_empty() {
            let opening = fragment[1].clone();
            let mut fields = opening.as_object().cloned().unwrap_or_default();
            fields.remove("part");
            fields.insert("type".into(), json!(TEXT_DELTA));
            fields.insert("delta".into(), json!(text));
            vec![Value::Object(fields)]
        } else {
            deltas.to_vec()
        };
        let (index, item_id) = self.anchor.clone().expect("anchor before join");
        let Some((echo_index, echo_id)) = self.echo.first().and_then(identity) else {
            return self.flush();
        };
        let Some((fragment_index, fragment_id)) = fragment.first().and_then(identity) else {
            return self.flush();
        };
        self.removed_indices.push(echo_index);
        self.removed_indices.push(fragment_index);
        self.removed_indices.sort_unstable();
        self.aliases.insert(echo_id, None);
        self.aliases.insert(fragment_id, Some(item_id.clone()));
        self.parts.push(text);
        self.tail = tail.to_vec();
        self.echo.clear();
        self.echo_deltas = [String::new(), String::new()];
        self.fragment.clear();
        openings
            .into_iter()
            .map(|mut frame| {
                frame["item_id"] = json!(item_id);
                frame["output_index"] = json!(index);
                self.deliver(frame)
            })
            .collect()
    }

    pub(super) fn feed(&mut self, frame: Value) -> Vec<Value> {
        if frame.is_null() {
            return Vec::new();
        }
        if !frame.is_object() {
            let mut out = self.flush();
            out.push(frame);
            return out;
        }
        let kind = frame
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if kind == "response.metadata" && frame.get("sequence_number").is_none_or(Value::is_null) {
            return vec![frame];
        }
        let frame_identity = identity(&frame);
        let item = frame.get("item").cloned().unwrap_or(Value::Null);

        if !self.provisional.is_empty() {
            if frame_identity == identity(&self.provisional[0])
                && self.provisional.len() < LOOKAHEAD_FRAMES
            {
                self.provisional.push(frame.clone());
                if kind == ITEM_DONE {
                    if period_only(&item) {
                        if let Some((index, item_id)) = frame_identity {
                            self.removed_indices.push(index);
                            self.removed_indices.sort_unstable();
                            self.aliases.insert(item_id, None);
                        }
                        self.provisional.clear();
                        return Vec::new();
                    }
                } else if reasoning_frame_matches(
                    &frame,
                    &(".".to_owned(), Some(".".to_owned())),
                    &mut self.provisional_deltas,
                ) {
                    return Vec::new();
                }
                return self.flush();
            }
            let mut out = self.flush();
            out.extend(self.feed(frame));
            return out;
        }

        if !self.fragment.is_empty() {
            if frame_identity == identity(&self.fragment[0])
                && self.fragment.len() < LOOKAHEAD_FRAMES
                && matches!(
                    kind.as_str(),
                    PART_ADDED | TEXT_DELTA | TEXT_DONE | PART_DONE | ITEM_DONE
                )
                && field_is_missing_or_zero(&frame, "content_index")
                && !truthy(frame.get("logprobs"))
            {
                self.fragment.push(frame.clone());
                return if kind == ITEM_DONE {
                    self.try_join()
                } else {
                    Vec::new()
                };
            }
        } else if !self.echo.is_empty() {
            if self
                .echo
                .last()
                .and_then(|frame| frame.get("type"))
                .and_then(Value::as_str)
                == Some(ITEM_DONE)
            {
                let echo_item_id = self.echo[0]
                    .get("item")
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str);
                if kind == ITEM_ADDED
                    && let Some(frame_identity) = &frame_identity
                    && self
                        .echo
                        .last()
                        .and_then(|frame| frame.get("output_index"))
                        .and_then(Value::as_i64)
                        == Some(frame_identity.0 - 1)
                    && Some(frame_identity.1.as_str())
                        != self.anchor.as_ref().map(|(_, id)| id.as_str())
                    && Some(frame_identity.1.as_str()) != echo_item_id
                    && !self.aliases.contains_key(&frame_identity.1)
                    && plain_message(&item)
                    && missing_or_empty_list(item.get("content"))
                {
                    self.fragment.push(frame.clone());
                    return Vec::new();
                }
            } else if frame_identity == identity(&self.echo[0])
                && self.echo.len() < LOOKAHEAD_FRAMES
            {
                self.echo.push(frame.clone());
                if let Some((_, reason)) = &self.reason
                    && reasoning_frame_matches(&frame, reason, &mut self.echo_deltas)
                {
                    return Vec::new();
                }
                return self.flush();
            }
        } else if !self.tail.is_empty() {
            if self.tail.len() < MESSAGE_CLOSE.len() {
                if frame_identity == self.anchor
                    && kind == MESSAGE_CLOSE[self.tail.len()]
                    && field_is_missing_or_zero(&frame, "content_index")
                {
                    self.tail.push(frame.clone());
                    if kind != ITEM_DONE {
                        return Vec::new();
                    }
                    if let Some(text) = closed_text(&self.tail) {
                        self.parts.push(text);
                        return Vec::new();
                    }
                    return self.flush();
                }
            } else if kind == ITEM_ADDED
                && let Some(frame_identity) = &frame_identity
                && self
                    .tail
                    .last()
                    .and_then(|frame| frame.get("output_index"))
                    .and_then(Value::as_i64)
                    == Some(frame_identity.0 - 1)
                && Some(frame_identity.1.as_str())
                    != self.anchor.as_ref().map(|(_, id)| id.as_str())
                && Some(frame_identity.1.as_str())
                    != self.reason.as_ref().map(|((_, id), _)| id.as_str())
                && !self.aliases.contains_key(&frame_identity.1)
                && item.as_object().is_some_and(|item| {
                    item.get("type").and_then(Value::as_str) == Some("reasoning")
                        && missing_or_empty_list(item.get("summary"))
                        && missing_or_empty_list(item.get("content"))
                        && only_fields(item, &["id", "type", "status", "summary", "content"])
                })
            {
                self.echo.push(frame.clone());
                return Vec::new();
            }
        }
        if !self.tail.is_empty() {
            let mut out = self.flush();
            out.extend(self.feed(frame));
            return out;
        }
        if kind == ITEM_ADDED
            && frame_identity.is_some()
            && item.as_object().is_some_and(|item| {
                item.get("type").and_then(Value::as_str) == Some("reasoning")
                    && !truthy(item.get("summary"))
                    && !truthy(item.get("content"))
                    && only_fields(item, &["id", "type", "status", "summary", "content"])
            })
        {
            self.provisional = vec![frame];
            self.provisional_deltas = [String::new(), String::new()];
            return Vec::new();
        }
        if let Some(((reason_index, _), _)) = &self.reason
            && kind == TEXT_DONE
            && frame_identity
                .as_ref()
                .is_some_and(|(index, _)| *index == reason_index + 1)
            && field_is_zero(&frame, "content_index")
            && !truthy(frame.get("logprobs"))
        {
            self.anchor = frame_identity;
            self.tail.push(frame);
            return Vec::new();
        }
        vec![self.commit(frame)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reasoning(id: &str, summary: &str) -> Value {
        json!({
            "id": id, "type": "reasoning", "status": "completed",
            "summary": [{"type": "summary_text", "text": summary}]
        })
    }

    fn message(id: &str, text: &str) -> Value {
        json!({
            "id": id, "type": "message", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]
        })
    }

    fn item_events(events: &mut Vec<Value>, item: &Value, deltas: &[&str]) {
        item_events_with_summary_done(events, item, deltas, None);
    }

    fn item_events_with_summary_done(
        events: &mut Vec<Value>,
        item: &Value,
        deltas: &[&str],
        summary_done_text: Option<&str>,
    ) {
        let index = events
            .iter()
            .filter(|event| event["type"] == ITEM_DONE)
            .count() as i64;
        let id = item["id"].as_str().unwrap();
        let mut opening = item.clone();
        opening["status"] = json!("in_progress");
        for field in ["summary", "content"] {
            if opening.get(field).is_some() {
                opening[field] = json!([]);
            }
        }
        events.push(json!({"type": ITEM_ADDED, "output_index": index, "item": opening}));
        if item["type"] == "reasoning" {
            let text = item["summary"][0]["text"].as_str().unwrap();
            for part in if deltas.is_empty() {
                vec![text]
            } else {
                deltas.to_vec()
            } {
                events.push(json!({
                    "type": "response.reasoning_summary_text.delta", "item_id": id,
                    "output_index": index, "summary_index": 0, "delta": part
                }));
            }
            events.push(json!({
                "type": "response.reasoning_summary_text.done", "item_id": id,
                "output_index": index, "summary_index": 0,
                "text": summary_done_text.unwrap_or(text)
            }));
        } else if item["type"] == "message" {
            let text = item["content"][0]["text"].as_str().unwrap();
            let part = item["content"][0].clone();
            events.push(json!({
                "type": PART_ADDED, "item_id": id, "output_index": index,
                "content_index": 0, "part": {"type": "output_text", "text": ""}
            }));
            for piece in if deltas.is_empty() {
                vec![text]
            } else {
                deltas.to_vec()
            } {
                events.push(json!({
                    "type": TEXT_DELTA, "item_id": id, "output_index": index,
                    "content_index": 0, "delta": piece
                }));
            }
            events.push(json!({
                "type": TEXT_DONE, "item_id": id, "output_index": index,
                "content_index": 0, "text": text
            }));
            events.push(json!({
                "type": PART_DONE, "item_id": id, "output_index": index,
                "content_index": 0, "part": part
            }));
        } else if item["type"] == "function_call" {
            let arguments = item["arguments"].as_str().unwrap_or("");
            events.push(json!({
                "type": "response.function_call_arguments.delta", "item_id": id,
                "output_index": index, "delta": arguments
            }));
            events.push(json!({
                "type": "response.function_call_arguments.done", "item_id": id,
                "output_index": index, "arguments": arguments
            }));
        }
        events.push(json!({"type": ITEM_DONE, "output_index": index, "item": item}));
    }

    fn terminal(events: &[Value]) -> Value {
        let output: Vec<Value> = events
            .iter()
            .filter(|event| event["type"] == ITEM_DONE)
            .map(|event| event["item"].clone())
            .collect();
        json!({"type": "response.completed", "response": {"id": "resp", "status": "completed", "output": output}})
    }

    #[test]
    fn repeated_summary_rejoins_text_fragments_into_one_message() {
        let mut events = Vec::new();
        item_events(
            &mut events,
            &reasoning("rs_0", "Organizing the Markdown sample"),
            &[],
        );
        item_events(&mut events, &message("msg_0", "one "), &[]);
        item_events(
            &mut events,
            &reasoning("rs_1", "Organizing the Markdown sample"),
            &[],
        );
        item_events(&mut events, &message("msg_1", "chunk"), &[]);
        events.push(terminal(&events));

        let mut rejoin = Rejoiner::new(true);
        let mut out = Vec::new();
        for event in events {
            out.extend(rejoin.feed(event));
        }
        out.extend(rejoin.flush());
        assert_eq!(rejoin.joined_count(), 1);
        let done: Vec<&Value> = out
            .iter()
            .filter(|event| event["type"] == ITEM_DONE)
            .map(|event| &event["item"])
            .collect();
        assert_eq!(done.len(), 2);
        assert_eq!(done[0]["id"], "rs_0");
        assert_eq!(done[1]["id"], "msg_0");
        assert_eq!(done[1]["content"][0]["text"], "one chunk");
        let text: String = out
            .iter()
            .filter(|event| event["type"] == TEXT_DELTA)
            .filter_map(|event| event["delta"].as_str())
            .collect();
        assert_eq!(text, "one chunk");
        let finished = out
            .iter()
            .rev()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(finished["response"]["output"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_repeat_with_different_words_is_not_an_echo() {
        let mut events = Vec::new();
        item_events(&mut events, &reasoning("rs_0", "First thought"), &[]);
        item_events(&mut events, &message("msg_0", "one "), &[]);
        item_events(&mut events, &reasoning("rs_1", "Different thought"), &[]);
        item_events(&mut events, &message("msg_1", "chunk"), &[]);
        let mut rejoin = Rejoiner::new(true);
        let mut out = Vec::new();
        for event in events {
            out.extend(rejoin.feed(event));
        }
        out.extend(rejoin.flush());
        assert_eq!(rejoin.joined_count(), 0);
        let done_ids: Vec<String> = out
            .iter()
            .filter(|event| event["type"] == ITEM_DONE)
            .map(|event| event["item"]["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(done_ids, ["rs_0", "msg_0", "rs_1", "msg_1"]);
    }

    #[test]
    fn period_only_reasoning_is_dropped_and_indexes_shift() {
        let dot = json!({
            "id": "r1", "type": "reasoning", "status": "completed",
            "summary": [{"type": "summary_text", "text": "."}],
            "content": [{"type": "reasoning_text", "text": "."}]
        });
        let tool = json!({"id":"fc1","type":"function_call","status":"completed"});
        let mut events = Vec::new();
        item_events(&mut events, &dot, &["."]);
        item_events(&mut events, &tool, &[]);
        let mut rejoin = Rejoiner::new(true);
        let mut out = Vec::new();
        for event in events {
            out.extend(rejoin.feed(event));
        }
        out.extend(rejoin.flush());
        assert!(out.iter().all(|event| {
            event.get("item_id").and_then(Value::as_str) != Some("r1")
                && event
                    .get("item")
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    != Some("r1")
        }));
        let added = out
            .iter()
            .find(|event| event["type"] == ITEM_ADDED)
            .unwrap();
        assert_eq!(added["item"]["id"], "fc1");
        assert_eq!(added["output_index"], 0);
    }

    #[test]
    fn ordinary_single_message_is_unchanged() {
        let mut events = Vec::new();
        item_events(&mut events, &message("m", "text"), &[]);
        let mut rejoin = Rejoiner::new(true);
        let out: Vec<Value> = events
            .into_iter()
            .flat_map(|event| rejoin.feed(event))
            .collect();
        assert_eq!(out.len(), 6);
        assert!(out.iter().any(|event| event["type"] == TEXT_DELTA));
    }

    fn deliver(events: Vec<Value>, join_messages: bool) -> (Vec<Value>, usize) {
        let mut rejoin = Rejoiner::new(join_messages);
        let mut out = Vec::new();
        for event in events {
            out.extend(rejoin.feed(event));
        }
        out.extend(rejoin.flush());
        (out, rejoin.joined_count())
    }

    fn done_ids(out: &[Value]) -> Vec<String> {
        out.iter()
            .filter(|event| event["type"] == ITEM_DONE)
            .filter_map(|event| event["item"]["id"].as_str())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn repeated_reasoning_joins_three_chunks_and_shifts_the_following_tool() {
        let chunks = ["1. Use `pri", "nt()` here.\n\n```text\nfa", "çade\n```"];
        let mut events = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            item_events(
                &mut events,
                &reasoning(&format!("rs_{index}"), "Organizing the Markdown sample"),
                &[],
            );
            item_events(&mut events, &message(&format!("msg_{index}"), chunk), &[]);
        }
        let tool = json!({
            "id": "fc_check", "type": "function_call", "call_id": "call_check",
            "name": "check", "arguments": "{\"ok\":true}", "status": "completed"
        });
        item_events(&mut events, &tool, &[]);
        events.push(terminal(&events));

        let (out, joined) = deliver(events, true);
        assert_eq!(joined, 2);
        assert_eq!(done_ids(&out), ["rs_0", "msg_0", "fc_check"]);
        let done: Vec<&Value> = out
            .iter()
            .filter(|event| event["type"] == ITEM_DONE)
            .collect();
        assert_eq!(done[0]["output_index"], 0);
        assert_eq!(done[1]["output_index"], 1);
        assert_eq!(done[2]["output_index"], 2);
        assert_eq!(done[1]["item"]["content"][0]["text"], chunks.concat());
        let text_deltas: Vec<&str> = out
            .iter()
            .filter(|event| event["type"] == TEXT_DELTA)
            .filter_map(|event| event["delta"].as_str())
            .collect();
        assert_eq!(text_deltas, chunks);
        assert!(
            out.iter()
                .filter(|event| event["type"] == TEXT_DELTA)
                .all(|event| {
                    event["item_id"] == "msg_0"
                        && event["output_index"] == 1
                        && event["content_index"] == 0
                })
        );
        assert_eq!(
            out.iter()
                .filter(|event| event["type"] == PART_ADDED)
                .count(),
            1
        );
        assert_eq!(
            out.iter()
                .filter(|event| event["type"] == TEXT_DONE)
                .count(),
            1
        );
        let finished = out.last().unwrap();
        assert_eq!(finished["type"], "response.completed");
        assert_eq!(finished["response"]["output"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn empty_summary_done_and_whitespace_echo_keep_markdown_together() {
        let original = "Review the first section\n\nCheck the image links";
        let echoed = "\n\n\n\nReview the first section Check the image links";
        let chunks = [
            "### 核对结果\n\n1. **标题简短直白、",
            "避用生僻缩写**：见 [本地",
            "说明](/tmp/example.md:12)，保留 `PAR",
            "Pi`。\n2. **核对图片**：完成。",
        ];
        let first_echo = [&echoed[..9], &echoed[9..]];
        let second_echo = ["\n\n\n\n"];
        let echo_cases: [&[&str]; 2] = [&first_echo, &second_echo];
        for streamed_echo in echo_cases {
            let mut events = Vec::new();
            for (index, chunk) in chunks.iter().enumerate() {
                let summary = if index == 0 { original } else { echoed };
                let deltas: &[&str] = if index == 0 { &[] } else { streamed_echo };
                item_events_with_summary_done(
                    &mut events,
                    &reasoning(&format!("rs_{index}"), summary),
                    deltas,
                    Some(""),
                );
                let mut item = message(&format!("msg_{index}"), chunk);
                item["content"][0]["logprobs"] = json!([]);
                item_events(&mut events, &item, &[]);
            }

            let (out, joined) = deliver(events, true);
            assert_eq!(joined, 3);
            assert_eq!(done_ids(&out), ["rs_0", "msg_0"]);
            let text: String = out
                .iter()
                .filter(|event| event["type"] == TEXT_DELTA)
                .filter_map(|event| event["delta"].as_str())
                .collect();
            assert_eq!(text, chunks.concat());
        }
    }

    #[test]
    fn blank_summary_done_does_not_hide_new_reasoning_text() {
        let mut events = Vec::new();
        item_events_with_summary_done(
            &mut events,
            &reasoning("rs_0", "Organizing the Markdown sample"),
            &[],
            Some(""),
        );
        item_events(&mut events, &message("msg_0", "First paragraph."), &[]);
        item_events_with_summary_done(
            &mut events,
            &reasoning("rs_1", "Organizing the Markdown sample"),
            &["New thought even if the completed item is stale"],
            Some(""),
        );
        item_events(&mut events, &message("msg_1", "Second paragraph."), &[]);

        let (out, joined) = deliver(events, true);
        assert_eq!(joined, 0);
        assert_eq!(done_ids(&out), ["rs_0", "msg_0", "rs_1", "msg_1"]);
        assert!(out.iter().any(|event| {
            event["type"] == "response.reasoning_summary_text.delta"
                && event["delta"] == "New thought even if the completed item is stale"
        }));
    }

    #[test]
    fn conflicting_streamed_suffix_is_not_overwritten_by_close_text() {
        let mut events = Vec::new();
        for (index, text) in ["The figure is ", "ready."].iter().enumerate() {
            item_events(
                &mut events,
                &reasoning(&format!("r{index}"), "Organizing the Markdown sample"),
                &[],
            );
            let deltas: &[&str] = if index == 1 { &["different"] } else { &[text] };
            item_events(&mut events, &message(&format!("m{index}"), text), deltas);
        }
        let (out, joined) = deliver(events, true);
        assert_eq!(joined, 0);
        assert_eq!(done_ids(&out), ["r0", "m0", "r1", "m1"]);
        assert!(out.iter().any(|event| event["delta"] == "different"));
    }

    #[test]
    fn repeated_items_are_unchanged_when_join_messages_is_false() {
        let mut events = Vec::new();
        for index in 0..2 {
            item_events(
                &mut events,
                &reasoning(&format!("rs_{index}"), "Organizing the Markdown sample"),
                &[],
            );
            item_events(
                &mut events,
                &message(&format!("msg_{index}"), "one chunk"),
                &[],
            );
        }
        let (out, joined) = deliver(events, false);
        assert_eq!(joined, 0);
        assert_eq!(done_ids(&out), ["rs_0", "msg_0", "rs_1", "msg_1"]);
    }

    #[test]
    fn period_without_a_delta_is_synthesized_under_the_anchor() {
        let mut events = Vec::new();
        item_events(
            &mut events,
            &reasoning("rs_0", "Organizing the Markdown sample"),
            &[],
        );
        item_events(&mut events, &message("body", "report"), &[]);
        item_events(
            &mut events,
            &reasoning("rs_1", "Organizing the Markdown sample"),
            &[],
        );

        let index = events
            .iter()
            .filter(|event| event["type"] == ITEM_DONE)
            .count() as i64;
        let item = message("period", ".");
        let mut opening = item.clone();
        opening["status"] = json!("in_progress");
        opening["content"] = json!([]);
        events.push(json!({"type": ITEM_ADDED, "output_index": index, "item": opening}));
        events.push(json!({
            "type": PART_ADDED, "item_id": "period", "output_index": index,
            "content_index": 0, "part": {"type": "output_text", "text": ""}
        }));
        events.push(json!({
            "type": TEXT_DONE, "item_id": "period", "output_index": index,
            "content_index": 0, "text": "."
        }));
        events.push(json!({
            "type": PART_DONE, "item_id": "period", "output_index": index,
            "content_index": 0, "part": item["content"][0]
        }));
        events.push(json!({"type": ITEM_DONE, "output_index": index, "item": item}));

        let (out, joined) = deliver(events, true);
        assert_eq!(joined, 1);
        assert_eq!(done_ids(&out), ["rs_0", "body"]);
        let done = out
            .iter()
            .find(|event| event["type"] == ITEM_DONE && event["item"]["id"] == "body")
            .unwrap();
        assert_eq!(done["item"]["content"][0]["text"], "report.");
        let deltas: Vec<&str> = out
            .iter()
            .filter(|event| event["type"] == TEXT_DELTA)
            .filter_map(|event| event["delta"].as_str())
            .collect();
        assert_eq!(deltas, ["report", "."]);
    }
}
