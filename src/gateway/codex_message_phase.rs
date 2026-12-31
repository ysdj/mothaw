//! Keep tool-prefacing assistant text from folding live Codex Desktop activity.
//!
//! Ports the original proxy's `codex_message_phase.py`: empty assistant
//! messages are held until text or a close proves them real, and provisional
//! phase-less/final-answer messages are streamed as commentary until their
//! place in the output is known.

use super::codex_commentary::CommentaryIndent;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

const ITEM_ADDED: &str = "response.output_item.added";
const ITEM_DONE: &str = "response.output_item.done";
const COMPLETED: &str = "response.completed";
const EMPTY_MESSAGE_TERMINALS: &[&str] = &[
    "response.completed",
    "response.incomplete",
    "response.failed",
];
const CALL_TYPES: &[&str] = &["function_call", "custom_tool_call"];

pub(crate) fn text_has_visible_content(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.chars()
            .any(|character| character != '\u{200b}' && !character.is_whitespace())
    })
}

fn python_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(items) => items.is_empty(),
        _ => false,
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

pub(super) fn message_id(item: &Value) -> Option<&str> {
    let object = item.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("message")
        || object.get("role").and_then(Value::as_str) != Some("assistant")
    {
        return None;
    }
    object.get("id").and_then(Value::as_str)
}

fn provisional_message_id(item: &Value) -> Option<&str> {
    let id = message_id(item)?;
    let phase = item.get("phase");
    (phase.is_none_or(Value::is_null) || phase.and_then(Value::as_str) == Some("final_answer"))
        .then_some(id)
}

fn is_client_call(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    if !object.get("call_id").is_some_and(python_truthy) {
        return false;
    }
    match object.get("type").and_then(Value::as_str) {
        Some(kind) if CALL_TYPES.contains(&kind) => true,
        Some("tool_search_call") => {
            object.get("execution").and_then(Value::as_str) == Some("client")
        }
        _ => false,
    }
}

pub(crate) fn empty_assistant_message(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    if message_id(item).is_none() {
        return false;
    }
    let allowed = ["id", "type", "role", "status", "phase", "content"];
    if object.iter().any(|(key, value)| {
        !allowed.contains(&key.as_str())
            && !(key == "synthetic" && value.as_bool() == Some(true))
            && !python_empty(value)
    }) {
        return false;
    }
    let Some(content) = object.get("content") else {
        return true;
    };
    if content.is_null() {
        return true;
    }
    if content.is_string() {
        return !text_has_visible_content(content);
    }
    let Some(parts) = content.as_array() else {
        return false;
    };
    for part in parts {
        let Some(part) = part.as_object() else {
            return false;
        };
        let field = match part.get("type").and_then(Value::as_str) {
            Some("refusal") => "refusal",
            Some("output_text") => "text",
            _ => return false,
        };
        let allowed = ["type", field, "annotations", "logprobs"];
        if part.keys().any(|key| !allowed.contains(&key.as_str())) {
            return false;
        }
        let text = part.get(field);
        if let Some(text) = text.filter(|text| !text.is_null())
            && (!text.is_string() || text_has_visible_content(text))
        {
            return false;
        }
        if ["annotations", "logprobs"]
            .iter()
            .filter_map(|key| part.get(*key))
            .any(python_truthy)
        {
            return false;
        }
    }
    true
}

fn frame_item_id(frame: &Value) -> Option<&str> {
    let object = frame.as_object()?;
    match object.get("type").and_then(Value::as_str) {
        Some(ITEM_ADDED | ITEM_DONE) => message_id(object.get("item")?),
        _ => object.get("item_id").and_then(Value::as_str),
    }
}

fn frame_any_item_id(frame: &Value) -> Option<&str> {
    let object = frame.as_object()?;
    match object.get("type").and_then(Value::as_str) {
        Some(ITEM_ADDED | ITEM_DONE) => object
            .get("item")
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty()),
        _ => object
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty()),
    }
}

fn frame_has_visible_text(frame: &Value) -> bool {
    let Some(object) = frame.as_object() else {
        return false;
    };
    match object.get("type").and_then(Value::as_str) {
        Some("response.output_text.delta" | "response.refusal.delta") => {
            object.get("delta").is_some_and(text_has_visible_content)
        }
        Some("response.output_text.done") => {
            object.get("text").is_some_and(text_has_visible_content)
        }
        Some("response.refusal.done") => {
            object.get("refusal").is_some_and(text_has_visible_content)
        }
        Some("response.content_part.added" | "response.content_part.done") => {
            let Some(part) = object.get("part").and_then(Value::as_object) else {
                return false;
            };
            match part.get("type").and_then(Value::as_str) {
                Some("output_text") => part.get("text").is_some_and(text_has_visible_content),
                Some("refusal") => part.get("refusal").is_some_and(text_has_visible_content),
                _ => false,
            }
        }
        _ => false,
    }
}

pub(super) fn output_text_mirror(output: &[Value]) -> String {
    let mut parts = String::new();
    for item in output {
        if message_id(item).is_none() {
            continue;
        }
        match item.get("content") {
            Some(Value::String(text)) => parts.push_str(text),
            Some(Value::Array(content)) => {
                for part in content {
                    if part.get("type").and_then(Value::as_str) == Some("output_text")
                        && let Some(text) = part.get("text").and_then(Value::as_str)
                    {
                        parts.push_str(text);
                    }
                }
            }
            _ => {}
        }
    }
    parts
}

fn output_index(value: &Value) -> Option<i128> {
    let number = value.as_number()?;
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

pub(crate) struct EmptyMessageStream {
    pending: Vec<Value>,
    candidates: HashMap<String, Option<i128>>,
    removed_indices: HashSet<i128>,
    removed_ids: HashSet<String>,
    output_indices: HashMap<i128, usize>,
    index_owners: HashMap<i128, HashSet<String>>,
    text_pending: HashMap<String, Vec<Value>>,
    text_visible_ids: HashSet<String>,
}

impl Default for EmptyMessageStream {
    fn default() -> Self {
        Self::new()
    }
}

impl EmptyMessageStream {
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::new(),
            candidates: HashMap::new(),
            removed_indices: HashSet::new(),
            removed_ids: HashSet::new(),
            output_indices: HashMap::new(),
            index_owners: HashMap::new(),
            text_pending: HashMap::new(),
            text_visible_ids: HashSet::new(),
        }
    }

    fn deliver_pending_text(&mut self, item_id: &str) -> Vec<Value> {
        let frames = self.text_pending.remove(item_id).unwrap_or_default();
        frames
            .into_iter()
            .filter_map(|frame| self.deliver(frame))
            .collect()
    }

    fn text_frame_value(frame: &Value) -> Option<&str> {
        let object = frame.as_object()?;
        match object.get("type").and_then(Value::as_str) {
            Some("response.output_text.delta") => object.get("delta").and_then(Value::as_str),
            Some("response.output_text.done") => object.get("text").and_then(Value::as_str),
            _ => None,
        }
    }

    fn kept_owner(&self, output_index: i128) -> bool {
        self.index_owners
            .get(&output_index)
            .is_some_and(|owners| owners.iter().any(|owner| !self.removed_ids.contains(owner)))
    }

    fn remove(&mut self, item_id: &str, output_index: Option<i128>) {
        self.removed_ids.insert(item_id.to_owned());
        if let Some(output_index) = output_index {
            self.removed_indices.insert(output_index);
        }
    }

    fn terminal_frame(&self, frame: Value) -> Value {
        let Some(response) = frame.get("response").and_then(Value::as_object) else {
            return frame;
        };
        let Some(output) = response.get("output").and_then(Value::as_array) else {
            return frame;
        };
        let kept: Vec<Value> = output
            .iter()
            .filter(|item| {
                message_id(item).is_none_or(|id| !self.removed_ids.contains(id))
                    && !empty_assistant_message(item)
            })
            .cloned()
            .collect();
        let mirror = response.get("output_text");
        let mut text = mirror.cloned();
        if let Some(Value::String(mirror_text)) = mirror {
            let mirror_string = Value::String(mirror_text.clone());
            if !text_has_visible_content(&Value::String(mirror_text.clone())) {
                text = Some(Value::String(String::new()));
            } else if kept.as_slice() != output.as_slice()
                && Value::String(output_text_mirror(output)) == mirror_string
            {
                text = Some(Value::String(output_text_mirror(&kept)));
            }
        }
        if kept.as_slice() == output.as_slice() && text.as_ref() == mirror {
            return frame;
        }
        let mut updated_response = response.clone();
        updated_response.insert("output".into(), Value::Array(kept));
        if text.as_ref() != mirror
            && let Some(text) = text
        {
            updated_response.insert("output_text".into(), text);
        }
        let mut updated = frame.as_object().cloned().unwrap_or_else(Map::new);
        updated.insert("response".into(), Value::Object(updated_response));
        Value::Object(updated)
    }

    fn deliver(&mut self, frame: Value) -> Option<Value> {
        if !frame.is_object() {
            return Some(frame);
        }
        let item_id = frame_item_id(&frame).map(str::to_owned);
        if item_id
            .as_deref()
            .is_some_and(|id| self.removed_ids.contains(id))
        {
            return None;
        }
        if let Some(index) = output_index(&frame["output_index"]) {
            if item_id.is_none() && self.removed_indices.contains(&index) && !self.kept_owner(index)
            {
                return None;
            }
            let next = self.output_indices.len();
            let compacted = *self.output_indices.entry(index).or_insert(next);
            let compacted_index = compacted as i128;
            if compacted_index != index {
                let mut updated = frame;
                updated["output_index"] = integer_json(compacted_index);
                return Some(updated);
            }
        }
        if frame
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| EMPTY_MESSAGE_TERMINALS.contains(&kind))
        {
            return Some(self.terminal_frame(frame));
        }
        Some(frame)
    }

    fn drain(&mut self) -> Vec<Value> {
        let pending = std::mem::take(&mut self.pending);
        self.candidates.clear();
        pending
            .into_iter()
            .filter_map(|frame| self.deliver(frame))
            .collect()
    }

    pub(crate) fn feed(&mut self, frame: Value) -> Vec<Value> {
        if !frame.is_object() {
            if self.pending.is_empty() {
                return vec![frame];
            }
            self.pending.push(frame);
            return Vec::new();
        }
        let kind = frame.get("type").and_then(Value::as_str).map(str::to_owned);
        if kind.as_deref() == Some("response.metadata")
            && frame.get("sequence_number").is_none_or(Value::is_null)
        {
            return vec![frame];
        }
        if let (Some(owner), Some(index)) = (
            frame_any_item_id(&frame).map(str::to_owned),
            output_index(&frame["output_index"]),
        ) {
            // An opening at the same index supersedes an unresolved empty item.
            if kind.as_deref() == Some(ITEM_ADDED)
                && let Some(replaced) = self.candidates.iter().find_map(|(id, candidate_index)| {
                    (*candidate_index == Some(index) && id != &owner).then(|| id.clone())
                })
            {
                self.candidates.remove(&replaced);
                self.remove(&replaced, Some(index));
            }
            self.index_owners.entry(index).or_default().insert(owner);
        }

        if let Some(text_value) = Self::text_frame_value(&frame).map(str::to_owned) {
            let text_item_id = frame
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if text_item_id.is_empty() {
                if !text_has_visible_content(&Value::String(text_value)) {
                    return Vec::new();
                }
            } else if !(!self.pending.is_empty() && self.candidates.contains_key(&text_item_id))
                && !self.removed_ids.contains(&text_item_id)
            {
                if self.text_visible_ids.contains(&text_item_id) {
                    // Fall through and deliver the frame normally.
                } else if text_has_visible_content(&Value::String(text_value)) {
                    self.text_visible_ids.insert(text_item_id.clone());
                    let mut delivered = self.deliver_pending_text(&text_item_id);
                    if let Some(frame) = self.deliver(frame) {
                        delivered.push(frame);
                    }
                    return delivered;
                } else {
                    self.text_pending
                        .entry(text_item_id)
                        .or_default()
                        .push(frame);
                    return Vec::new();
                }
            }
        }

        if self.pending.is_empty() {
            if kind.as_deref() == Some(ITEM_DONE)
                && let Some(item_id) = frame.get("item").and_then(message_id).map(str::to_owned)
                && empty_assistant_message(&frame["item"])
            {
                self.text_pending.remove(&item_id);
                self.text_visible_ids.remove(&item_id);
                let index = output_index(&frame["output_index"]);
                self.remove(&item_id, index);
                return Vec::new();
            }
            if kind.as_deref() == Some(ITEM_ADDED)
                && let Some(item_id) = frame.get("item").and_then(message_id).map(str::to_owned)
                && empty_assistant_message(&frame["item"])
            {
                let index = output_index(&frame["output_index"]);
                self.pending.push(frame);
                self.candidates.insert(item_id, index);
                return Vec::new();
            }
            return self.deliver(frame).into_iter().collect();
        }

        self.pending.push(frame);
        let frame = self
            .pending
            .last()
            .expect("pending frame was just pushed")
            .clone();
        if kind.as_deref() == Some(ITEM_ADDED)
            && let Some(item_id) = frame.get("item").and_then(message_id).map(str::to_owned)
            && empty_assistant_message(&frame["item"])
        {
            let index = output_index(&frame["output_index"]);
            self.candidates.insert(item_id, index);
        }

        if kind
            .as_deref()
            .is_some_and(|kind| EMPTY_MESSAGE_TERMINALS.contains(&kind))
        {
            self.text_pending.clear();
            let visible: HashSet<String> = frame
                .get("response")
                .and_then(|response| response.get("output"))
                .and_then(Value::as_array)
                .map(|output| {
                    output
                        .iter()
                        .filter(|item| !empty_assistant_message(item))
                        .filter_map(|item| message_id(item).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let candidates: Vec<_> = self
                .candidates
                .iter()
                .map(|(item_id, index)| (item_id.clone(), *index))
                .collect();
            for (item_id, output_index) in candidates {
                if !visible.contains(&item_id) {
                    self.remove(&item_id, output_index);
                }
            }
            return self.drain();
        }

        if let Some(item_id) = frame_item_id(&frame).map(str::to_owned)
            && let Some(output_index) = self.candidates.get(&item_id).copied()
        {
            if kind.as_deref() == Some(ITEM_DONE) {
                if empty_assistant_message(&frame["item"]) {
                    self.remove(&item_id, output_index);
                    self.text_pending.remove(&item_id);
                    self.text_visible_ids.remove(&item_id);
                }
                self.candidates.remove(&item_id);
            } else if frame_has_visible_text(&frame) {
                self.candidates.remove(&item_id);
                self.text_visible_ids.insert(item_id);
            }
        }
        if self.candidates.is_empty() {
            self.drain()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn finish(&mut self) -> Vec<Value> {
        self.text_pending.clear();
        let candidates: Vec<_> = self
            .candidates
            .iter()
            .map(|(item_id, output_index)| (item_id.clone(), *output_index))
            .collect();
        for (item_id, output_index) in candidates {
            self.remove(&item_id, output_index);
        }
        if self.pending.is_empty() {
            Vec::new()
        } else {
            self.drain()
        }
    }
}

fn non_null_phase(value: Option<&Value>) -> Option<Value> {
    value.filter(|value| !value.is_null()).cloned()
}

fn closing_phase(close: &Value, last_call_index: i64, following: Option<&Value>) -> Option<Value> {
    if let Some(following) = following
        && following.get("type").and_then(Value::as_str) == Some(COMPLETED)
        && let Some(output) = following
            .get("response")
            .and_then(|response| response.get("output"))
            .and_then(Value::as_array)
    {
        let close_id = close
            .get("item")
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str);
        if let Some(index) = output.iter().position(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| Some(id) == close_id)
        }) {
            if output[index + 1..].iter().any(is_client_call) {
                return Some(Value::String("commentary".into()));
            }
            if let Some(phase) = non_null_phase(output[index].get("phase")) {
                return Some(phase);
            }
        }
    }
    if let Some(index) = output_index(&close["output_index"])
        && index < i128::from(last_call_index)
    {
        return Some(Value::String("commentary".into()));
    }
    None
}

pub(crate) struct ActivityPhaseStream {
    commentary_indent: CommentaryIndent,
    provisional_items: HashSet<String>,
    inferred_phases: HashMap<String, Value>,
    last_call_index: i64,
    close: Option<Value>,
}

impl Default for ActivityPhaseStream {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityPhaseStream {
    pub(crate) fn new() -> Self {
        Self {
            commentary_indent: CommentaryIndent::default(),
            provisional_items: HashSet::new(),
            inferred_phases: HashMap::new(),
            last_call_index: -1,
            close: None,
        }
    }

    fn finish_frame(&mut self, mut frame: Value, phase: Option<Value>) -> Value {
        let Some(phase) = phase else {
            return frame;
        };
        if let Some(item) = frame.get_mut("item")
            && let Some(id) = message_id(item).map(str::to_owned)
        {
            if non_null_phase(item.get("phase")).as_ref() != Some(&phase) {
                self.inferred_phases.insert(id, phase.clone());
            }
            item["phase"] = phase;
        }
        frame
    }

    pub(crate) fn feed(&mut self, frame: Value) -> Vec<Value> {
        self.commentary_indent
            .feed(frame)
            .into_iter()
            .flat_map(|frame| self.feed_phase(frame))
            .collect()
    }

    fn feed_phase(&mut self, mut frame: Value) -> Vec<Value> {
        let kind = frame.get("type").and_then(Value::as_str).map(str::to_owned);
        let item = (matches!(kind.as_deref(), Some(ITEM_ADDED | ITEM_DONE)))
            .then(|| frame.get("item").cloned())
            .flatten();
        if let Some(item) = item.as_ref()
            && is_client_call(item)
            && let Some(index) = output_index(&frame["output_index"])
        {
            let index = i64::try_from(index).unwrap_or(if index < 0 { i64::MIN } else { i64::MAX });
            self.last_call_index = self.last_call_index.max(index);
        }
        let mut delivered = Vec::new();
        if let Some(close) = self.close.take() {
            let phase = closing_phase(&close, self.last_call_index, Some(&frame));
            delivered.push(self.finish_frame(close, phase));
        }

        if kind.as_deref() == Some(ITEM_ADDED)
            && let Some(item) = item.as_ref()
            && let Some(item_id) = provisional_message_id(item)
        {
            self.provisional_items.insert(item_id.to_owned());
            if let Some(item) = frame.get_mut("item") {
                item["phase"] = "commentary".into();
            }
        } else if kind.as_deref() == Some(ITEM_DONE)
            && let Some(item) = item.as_ref()
            && let Some(item_id) = item.get("id").and_then(Value::as_str)
            && self.provisional_items.remove(item_id)
        {
            let phase = closing_phase(&frame, self.last_call_index, None);
            if phase.is_none() {
                self.close = Some(frame);
                return delivered;
            }
            frame = self.finish_frame(frame, phase);
        }

        if kind.as_deref() == Some(COMPLETED)
            && !self.inferred_phases.is_empty()
            && let Some(output) = frame
                .get_mut("response")
                .and_then(|response| response.get_mut("output"))
                .and_then(Value::as_array_mut)
        {
            for item in output {
                let Some(id) = message_id(item).map(str::to_owned) else {
                    continue;
                };
                if let Some(phase) = self.inferred_phases.get(&id) {
                    item["phase"] = phase.clone();
                }
            }
        }
        delivered.push(frame);
        delivered
    }

    pub(crate) fn finish(&mut self) -> Vec<Value> {
        let mut frames: Vec<_> = self
            .commentary_indent
            .finish()
            .into_iter()
            .flat_map(|frame| self.feed_phase(frame))
            .collect();
        frames.extend(self.close.take());
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(id: &str, text: &str) -> Value {
        json!({
            "id": id,
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]
        })
    }

    fn call(id: &str) -> Value {
        json!({
            "id": id,
            "type": "function_call",
            "call_id": format!("call_{id}"),
            "name": "check",
            "arguments": "{}",
            "status": "completed"
        })
    }

    fn item_events(index: usize, item: Value, deltas: &[&str]) -> Vec<Value> {
        let id = item["id"].as_str().unwrap().to_owned();
        let mut events = vec![json!({
            "type": ITEM_ADDED,
            "output_index": index,
            "item": {"id": id, "type": item["type"], "role": "assistant", "status": "in_progress", "content": []}
        })];
        if item["type"] == "message" {
            let part = item["content"][0].clone();
            events.push(json!({
                "type": "response.content_part.added",
                "item_id": id,
                "output_index": index,
                "content_index": 0,
                "part": {"type": "output_text", "text": ""}
            }));
            for delta in deltas {
                events.push(json!({
                    "type": "response.output_text.delta",
                    "item_id": id,
                    "output_index": index,
                    "content_index": 0,
                    "delta": delta
                }));
            }
            events.push(json!({
                "type": "response.output_text.done",
                "item_id": id,
                "output_index": index,
                "content_index": 0,
                "text": part["text"]
            }));
            events.push(json!({
                "type": "response.content_part.done",
                "item_id": id,
                "output_index": index,
                "content_index": 0,
                "part": part
            }));
        } else if item["type"] == "function_call" {
            events.push(json!({
                "type": "response.function_call_arguments.delta",
                "item_id": id,
                "output_index": index,
                "delta": item["arguments"]
            }));
            events.push(json!({
                "type": "response.function_call_arguments.done",
                "item_id": id,
                "output_index": index,
                "arguments": item["arguments"]
            }));
        }
        events.push(json!({"type": ITEM_DONE, "output_index": index, "item": item}));
        events
    }

    #[test]
    fn synthetic_whitespace_commentary_is_dropped_and_indexes_compact() {
        let empty_id = "msg_synthetic_space_synthetic_fixture";
        let part = json!({"type":"output_text","text":" ","annotations":[],"logprobs":[]});
        let empty = json!({"id":empty_id,"type":"message","role":"assistant","status":"completed","synthetic":true,"content":[part.clone()]});
        let mut empty_add = empty.clone();
        empty_add["status"] = "in_progress".into();
        empty_add["phase"] = "commentary".into();
        empty_add["content"] = json!([]);
        let mut empty_part_added = part.clone();
        empty_part_added["text"] = "".into();
        let answer = message("msg_answer", "Checking the file.");
        let call = call("fc_check");
        let mut events = vec![
            json!({"type":ITEM_ADDED,"output_index":0,"synthetic":true,"item":empty_add}),
            json!({"type":"response.content_part.added","item_id":empty_id,"output_index":0,"content_index":0,"part":empty_part_added}),
            json!({"type":"response.content_part.done","item_id":empty_id,"output_index":0,"content_index":0,"part":part}),
            json!({"type":ITEM_DONE,"output_index":0,"item":empty}),
        ];
        events.extend(item_events(1, answer.clone(), &["Checking the file."]));
        events.extend(item_events(2, call.clone(), &[]));
        let completed = json!({
            "type": COMPLETED,
            "response": {"output":[answer, call], "output_text":"Checking the file."}
        });

        let mut stream = EmptyMessageStream::new();
        let mut frames = Vec::new();
        for event in events.into_iter().chain([completed]) {
            frames.extend(stream.feed(event));
        }
        frames.extend(stream.finish());

        assert!(!frames.iter().any(|frame| {
            frame.get("item_id").and_then(Value::as_str) == Some(empty_id)
                || frame
                    .get("item")
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    == Some(empty_id)
        }));
        let done: Vec<_> = frames
            .iter()
            .filter(|frame| frame["type"] == ITEM_DONE)
            .map(|frame| (frame["output_index"].clone(), frame["item"].clone()))
            .collect();
        assert_eq!(
            done,
            vec![(json!(0), answer.clone()), (json!(1), call.clone())]
        );
        let terminal = frames.last().unwrap();
        assert_eq!(terminal["response"]["output"], json!([answer, call]));
        assert_eq!(terminal["response"]["output_text"], "Checking the file.");
    }

    #[test]
    fn empty_message_that_never_closes_releases_following_tool_at_index_zero() {
        let call = call("fc_check");
        let mut events = vec![
            json!({"type":ITEM_ADDED,"output_index":0,"item":{"id":"msg_empty","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":ITEM_ADDED,"output_index":1,"item":{"id":"fc_check","type":"function_call","call_id":"call_fc_check","name":"check","arguments":"","status":"in_progress"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_check","output_index":1,"delta":"{}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_check","output_index":1,"arguments":"{}"}),
            json!({"type":ITEM_DONE,"output_index":1,"item":call}),
        ];
        events.push(json!({"type":"response.completed","response":{"output":[call]}}));

        let mut stream = EmptyMessageStream::new();
        let mut frames = Vec::new();
        for event in events {
            frames.extend(stream.feed(event));
        }
        frames.extend(stream.finish());
        let added = frames
            .iter()
            .find(|frame| frame["type"] == ITEM_ADDED && frame["item"]["id"] == "fc_check")
            .unwrap();
        assert_eq!(added["output_index"], 0);
        assert!(!frames.iter().any(|frame| {
            frame.get("item_id").and_then(Value::as_str) == Some("msg_empty")
                || frame
                    .get("item")
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    == Some("msg_empty")
        }));
    }

    #[test]
    fn whitespace_only_frames_without_an_owner_are_dropped() {
        let mut stream = EmptyMessageStream::new();
        assert!(
            stream
                .feed(json!({"type":"response.output_text.delta","output_index":0,"delta":" "}))
                .is_empty()
        );
        assert!(
            stream
                .feed(json!({"type":"response.output_text.done","output_index":0,"text":" "}))
                .is_empty()
        );
        let done = stream.feed(json!({
            "type":ITEM_DONE,
            "output_index":0,
            "item":message("msg-whitespace-only-done"," ")
        }));
        assert!(done.is_empty());
        let terminal = stream.feed(json!({"type":COMPLETED,"response":{"output":[]}}));
        assert_eq!(
            terminal,
            vec![json!({"type":COMPLETED,"response":{"output":[]}})]
        );
    }

    #[test]
    fn whitespace_prefix_is_preserved_when_the_item_becomes_visible() {
        let answer = message("msg_answer", "\n\n\u{200b}清单：\n\n- 保留 👩‍💻");
        let mut stream = EmptyMessageStream::new();
        let mut frames = Vec::new();
        frames.extend(stream.feed(json!({
            "type":ITEM_ADDED,"output_index":0,
            "item":{"id":"msg_answer","type":"message","role":"assistant","status":"in_progress","content":[]}
        })));
        for delta in ["\n\n", "\u{200b}", "清单：\n\n", "- 保留 👩‍💻"] {
            frames.extend(stream.feed(json!({
                "type":"response.output_text.delta","item_id":"msg_answer","output_index":0,"content_index":0,"delta":delta
            })));
        }
        let deltas: String = frames
            .iter()
            .filter(|frame| frame["type"] == "response.output_text.delta")
            .filter_map(|frame| frame["delta"].as_str())
            .collect();
        assert_eq!(deltas, answer["content"][0]["text"]);
    }

    #[test]
    fn indented_commentary_prose_is_plain_text_in_each_stream_event() {
        let text = "远端输入被截断，我会检查 `Get-NetAdapter` 的输出。\n\n    example()";
        let raw = format!("    {text}");
        let mut progress = message("msg_progress", &raw);
        progress["phase"] = "commentary".into();
        let mut events = item_events(
            0,
            progress.clone(),
            &["  ", "  远端", &text["远端".len()..]],
        );
        events[0]["item"]["phase"] = "commentary".into();
        let call = call("fc_check");
        events.extend(item_events(1, call.clone(), &[]));
        events.push(json!({"type": COMPLETED, "response": {"output": [progress, call], "output_text": raw}}));

        let mut stream = ActivityPhaseStream::new();
        let mut frames: Vec<_> = events
            .into_iter()
            .flat_map(|event| stream.feed(event))
            .collect();
        frames.extend(stream.finish());
        let progress_deltas: String = frames
            .iter()
            .filter(|frame| frame["type"] == "response.output_text.delta")
            .filter_map(|frame| frame["delta"].as_str())
            .collect();
        assert!(
            progress_deltas == text,
            "the progress deltas should remove only the opening indent"
        );
        assert!(
            frames
                .iter()
                .any(|frame| frame["type"] == "response.output_text.done" && frame["text"] == text)
        );
        assert!(
            frames
                .iter()
                .any(|frame| frame["type"] == "response.content_part.done"
                    && frame["part"]["text"] == text)
        );
        assert!(frames.iter().any(|frame| frame["type"] == ITEM_DONE
            && frame["item"]["id"] == "msg_progress"
            && frame["item"]["content"][0]["text"] == text));
        let response = &frames.last().unwrap()["response"];
        assert!(response["output"][0]["content"][0]["text"] == text);
        assert!(response["output_text"] == text);
        assert!(response["output"][1]["arguments"] == "{}");
    }

    #[test]
    fn provisional_message_streams_as_commentary_until_a_following_call_is_known() {
        let call = call("fc_check");
        let mut stream = ActivityPhaseStream::new();
        let added = stream.feed(json!({
            "type":ITEM_ADDED,"output_index":0,
            "item":{"id":"msg_progress","type":"message","role":"assistant","status":"in_progress","content":[]}
        }));
        assert_eq!(added[0]["item"]["phase"], "commentary");
        let mut frames = Vec::new();
        frames.extend(stream.feed(json!({
            "type":"response.output_text.delta","item_id":"msg_progress","output_index":0,"delta":"Checking"
        })));
        let before_close = frames.len();
        frames.extend(stream.feed(json!({
            "type":ITEM_DONE,"output_index":0,
            "item":{"id":"msg_progress","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Checking the file."}]}
        })));
        assert_eq!(frames.len(), before_close, "the close waits for lookahead");
        let mut with_terminal = stream.feed(json!({
            "type":COMPLETED,
            "response":{"output":[
                {"id":"msg_progress","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Checking the file."}]},
                call
            ]}
        }));
        frames.append(&mut with_terminal);
        frames.extend(stream.finish());
        let done = frames
            .iter()
            .find(|frame| frame["type"] == ITEM_DONE)
            .unwrap();
        assert_eq!(done["item"]["phase"], "commentary");
        let terminal = frames
            .iter()
            .find(|frame| frame["type"] == COMPLETED)
            .unwrap();
        assert_eq!(terminal["response"]["output"][0]["phase"], "commentary");
    }
}
