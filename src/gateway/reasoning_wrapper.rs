//! Clean leaked reasoning-wrapper markers from Responses text.
//!
//! Ports the original proxy's `responses_output._strip_reasoning_wrapper` /
//! `_sanitize_reasoning_wrapper_event` / request-replay cleanup.

use serde_json::Value;
use std::collections::HashMap;

const TAGS: &[&str] = &["thinking", "think", "budget:thinking"];
const UNAVAILABLE: &str = "[reasoning unavailable]";
const ANALYSIS_OPEN: &str = "<analysis>";
const ANALYSIS_CLOSE: &str = "</analysis>";
const SUMMARY_OPEN: &str = "<summary>";
const SUMMARY_CLOSE: &str = "</summary>";
const PART_TYPES: &[&str] = &["output_text", "reasoning_text", "summary_text"];

fn starts_at(chars: &[char], at: usize, token: &str) -> bool {
    let mut i = at;
    for c in token.chars() {
        if chars.get(i) != Some(&c) {
            return false;
        }
        i += 1;
    }
    true
}

fn find_at(chars: &[char], from: usize, token: &str) -> Option<usize> {
    let first: Vec<char> = token.chars().collect();
    if first.is_empty() || chars.len() < first.len() {
        return None;
    }
    (from..=chars.len() - first.len()).find(|&i| chars[i..i + first.len()] == first[..])
}

fn text(chars: &[char]) -> String {
    chars.iter().collect()
}

fn is_line_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn strip_unavailable_prefix(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut pos = 0usize;
    let mut removed = false;
    loop {
        let mut probe = pos;
        while chars.get(probe).is_some_and(|c| is_line_ws(*c)) {
            probe += 1;
        }
        if starts_at(&chars, probe, UNAVAILABLE) {
            pos = probe + UNAVAILABLE.chars().count();
            removed = true;
        } else {
            break;
        }
    }
    if !removed {
        return input.to_owned();
    }
    while chars.get(pos).is_some_and(|c| is_line_ws(*c)) {
        pos += 1;
    }
    text(&chars[pos..])
}

fn strip_unavailable_line_start(input: &str) -> String {
    map_lines(input, |line| {
        let chars: Vec<char> = line.chars().collect();
        let mut pos = 0;
        while chars.get(pos).is_some_and(|c| matches!(c, ' ' | '\t')) {
            pos += 1;
        }
        if !starts_at(&chars, pos, UNAVAILABLE) {
            return line.to_owned();
        }
        pos += UNAVAILABLE.chars().count();
        while chars.get(pos).is_some_and(|c| matches!(c, ' ' | '\t')) {
            pos += 1;
        }
        text(&chars[pos..])
    })
}

fn strip_leading_analysis_block(input: &str) -> String {
    let stripped = input.trim_start_matches(is_line_ws);
    if !stripped.starts_with(ANALYSIS_OPEN) {
        return input.to_owned();
    }
    let Some(close) = stripped.find(ANALYSIS_CLOSE) else {
        return String::new();
    };
    stripped[close + ANALYSIS_CLOSE.len()..]
        .trim_start_matches(is_line_ws)
        .to_owned()
}

pub(super) fn wrapper_opener(chars: &[char]) -> Option<(&'static str, usize, usize)> {
    let mut start = 0usize;
    while chars.get(start).is_some_and(|c| c.is_whitespace()) {
        start += 1;
    }
    for tag in TAGS {
        let full = format!("<{tag}>");
        if starts_at(chars, start, &full) {
            return Some((tag, start, start + full.chars().count()));
        }
        let bare = format!("<{tag}");
        if starts_at(chars, start, &bare) {
            let end = start + bare.chars().count();
            let Some(following) = chars.get(end).copied() else {
                return Some((tag, start, end));
            };
            if following.is_whitespace()
                || matches!(following, '[' | '(')
                || following.is_ascii_uppercase()
                || ('\u{3400}'..='\u{9fff}').contains(&following)
            {
                return Some((tag, start, end));
            }
        }
    }
    None
}

pub(super) fn opener_incomplete(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    let chars: Vec<char> = input.chars().collect();
    let mut start = 0usize;
    while chars.get(start).is_some_and(|c| c.is_whitespace()) {
        start += 1;
    }
    let remainder = text(&chars[start..]);
    if remainder.is_empty() {
        return true;
    }
    TAGS.iter()
        .map(|tag| format!("<{tag}>"))
        .any(|full| remainder != full && full.starts_with(&remainder))
}

fn pending_len(input: &str) -> usize {
    if input.is_empty() {
        return 0;
    }
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut best = 0usize;
    let boundary = |prefix: &[char]| {
        prefix.is_empty()
            || prefix
                .last()
                .is_some_and(|c| matches!(c, '\n' | '\r' | '>' | ']' | ' ' | '\t'))
    };
    let suffix_matches = |token: &str, length: usize| -> bool {
        let prefix: Vec<char> = token.chars().take(length).collect();
        n >= length && chars[n - length..] == prefix[..]
    };
    for tag in TAGS {
        for (token, needs_boundary) in [(format!("<{tag}>"), true), (format!("</{tag}>"), false)] {
            let len_chars = token.chars().count();
            for length in 1..len_chars {
                if length > best && suffix_matches(&token, length) {
                    let prefix = &chars[..n - length];
                    if !needs_boundary || boundary(prefix) {
                        best = length;
                    }
                }
            }
        }
    }
    let marker_len = UNAVAILABLE.chars().count();
    for length in 1..marker_len {
        if length > best && suffix_matches(UNAVAILABLE, length) {
            best = length;
        }
    }
    for (token, needs_boundary) in [
        (ANALYSIS_OPEN, true),
        (ANALYSIS_CLOSE, false),
        (SUMMARY_OPEN, true),
        (SUMMARY_CLOSE, false),
    ] {
        let len_chars = token.chars().count();
        for length in 1..len_chars {
            if length <= best || !suffix_matches(token, length) {
                continue;
            }
            let prefix = &chars[..n - length];
            if !needs_boundary || boundary(prefix) {
                best = length;
            }
        }
    }
    best
}

fn map_lines(input: &str, mut f: impl FnMut(&str) -> String) -> String {
    let mut out = String::with_capacity(input.len());
    for part in input.split_inclusive('\n') {
        let (content, terminator) = if let Some(body) = part.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = part.strip_suffix('\n') {
            (body, "\n")
        } else {
            (part, "")
        };
        out.push_str(&f(content));
        out.push_str(terminator);
    }
    out
}

fn is_wrapper_token(token: &str) -> bool {
    TAGS.iter()
        .any(|tag| token == format!("<{tag}>") || token == format!("</{tag}>"))
}

fn remove_standalone_wrapper_lines(input: &str) -> String {
    map_lines(input, |line| {
        let trimmed = line.trim_matches(|c| matches!(c, ' ' | '\t'));
        if is_wrapper_token(trimmed) {
            String::new()
        } else {
            line.to_owned()
        }
    })
}

fn remove_summary_tag_lines(input: &str) -> String {
    map_lines(input, |line| {
        let trimmed = line.trim_matches(|c| matches!(c, ' ' | '\t'));
        if trimmed == SUMMARY_OPEN || trimmed == SUMMARY_CLOSE {
            String::new()
        } else {
            line.to_owned()
        }
    })
}

fn remove_line_end_closers(input: &str) -> String {
    map_lines(input, |line| {
        let mut current = line
            .trim_end_matches(|c| matches!(c, ' ' | '\t'))
            .to_owned();
        loop {
            let mut changed = false;
            for tag in TAGS {
                let closer = format!("</{tag}>");
                if current.ends_with(&closer) {
                    let before = current[..current.len() - closer.len()]
                        .trim_end_matches(|c| matches!(c, ' ' | '\t'))
                        .to_owned();
                    current = before;
                    changed = true;
                    break;
                }
            }
            if !changed {
                break;
            }
        }
        current
    })
}

fn remove_line_start_openers(input: &str) -> String {
    map_lines(input, |line| {
        let chars: Vec<char> = line.chars().collect();
        let mut indent = 0usize;
        while chars.get(indent).is_some_and(|c| matches!(c, ' ' | '\t')) {
            indent += 1;
        }
        for tag in TAGS {
            let opener = format!("<{tag}");
            if !starts_at(&chars, indent, &opener) {
                continue;
            }
            let after = indent + opener.chars().count();
            match chars.get(after).copied() {
                Some('>') => {
                    return text(&chars[after + 1..]);
                }
                None => return String::new(),
                Some(c) if matches!(c, ' ' | '\t') => {
                    let rest = text(&chars[after..]);
                    if rest.trim_matches(|c| matches!(c, ' ' | '\t')).is_empty() {
                        return String::new();
                    }
                }
                Some(c)
                    if c.is_ascii_uppercase()
                        || matches!(c, '[' | '(')
                        || ('\u{3400}'..='\u{9fff}').contains(&c) =>
                {
                    return text(&chars[after..]);
                }
                _ => {}
            }
        }
        line.to_owned()
    })
}

fn strip_summary_wrapper(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut pos = 0usize;
    while chars.get(pos).is_some_and(|c| is_line_ws(*c)) {
        pos += 1;
    }
    if !starts_at(&chars, pos, SUMMARY_OPEN) {
        return input.to_owned();
    }
    pos += SUMMARY_OPEN.chars().count();
    while chars.get(pos).is_some_and(|c| matches!(c, ' ' | '\t')) {
        pos += 1;
    }
    if chars.get(pos) == Some(&'\r') && chars.get(pos + 1) == Some(&'\n') {
        pos += 2;
    } else if chars.get(pos) == Some(&'\n') {
        pos += 1;
    }
    let mut cleaned = text(&chars[pos..]);
    cleaned = remove_summary_tag_lines(&cleaned);
    if let Some(index) = cleaned.rfind(SUMMARY_CLOSE) {
        let suffix = &cleaned[index + SUMMARY_CLOSE.len()..];
        if suffix.chars().all(is_line_ws) {
            let before = cleaned[..index].trim_end_matches(|c| matches!(c, ' ' | '\t'));
            cleaned = before.to_owned();
        }
    }
    cleaned
}

pub(super) fn strip(input: &str) -> String {
    let mut cleaned = strip_unavailable_prefix(input);
    cleaned = strip_unavailable_line_start(&cleaned);
    cleaned = strip_leading_analysis_block(&cleaned);
    let chars: Vec<char> = cleaned.chars().collect();
    if let Some((tag, start, end)) = wrapper_opener(&chars) {
        let closer = format!("</{tag}>");
        let malformed = !starts_at(&chars, start, &format!("<{tag}>"));
        if let Some(index) = find_at(&chars, end, &closer) {
            let mut body = text(&chars[end..index]);
            if malformed && body.ends_with("]>") {
                body.pop();
            }
            let before = text(&chars[..start]);
            let after = text(&chars[index + closer.chars().count()..]);
            cleaned = format!("{before}{body}{after}");
        } else {
            let trailing = pending_suffix(&text(&chars[end..]), &closer);
            let body_chars = &chars[end..chars.len() - trailing];
            let mut body = text(body_chars);
            if malformed && body.ends_with("]>") {
                body.pop();
            }
            cleaned = format!("{}{body}", text(&chars[..start]));
        }
    }
    cleaned = remove_standalone_wrapper_lines(&cleaned);
    cleaned = remove_line_end_closers(&cleaned);
    cleaned = remove_line_start_openers(&cleaned);
    cleaned = strip_unavailable_prefix(&cleaned);
    cleaned = strip_unavailable_line_start(&cleaned);
    cleaned = strip_leading_analysis_block(&cleaned);
    strip_summary_wrapper(&cleaned)
}

fn pending_suffix(text: &str, token: &str) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let target: Vec<char> = token.chars().collect();
    for length in (1..target.len()).rev() {
        if chars.len() >= length && chars[chars.len() - length..] == target[..length] {
            return length;
        }
    }
    0
}

#[derive(Default)]
struct Filter {
    seen: String,
    emitted: String,
}

impl Filter {
    fn consume(&mut self, delta: &str) -> String {
        if delta.is_empty() {
            return String::new();
        }
        self.seen.push_str(delta);
        if opener_incomplete(&self.seen) {
            return String::new();
        }
        let pending = pending_len(&self.seen);
        let candidate = if pending > 0 {
            let byte_cut = self.seen.len() - pending;
            &self.seen[..byte_cut]
        } else {
            self.seen.as_str()
        };
        let visible = strip(candidate);
        if !visible.starts_with(&self.emitted) {
            self.emitted = visible.clone();
            return visible;
        }
        let out = visible[self.emitted.len()..].to_owned();
        self.emitted = visible;
        out
    }
}

#[derive(Default)]
pub(super) struct WrapperState {
    filters: HashMap<String, Filter>,
}

impl WrapperState {
    fn consume_delta(&mut self, key: &str, delta: &str) -> String {
        self.filters
            .entry(key.to_owned())
            .or_default()
            .consume(delta)
    }
}

fn clean_message_item(item: &mut Value) -> bool {
    if item["type"] != "message" {
        return false;
    }
    let Some(parts) = item["content"].as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for part in parts {
        if part["type"] != "output_text" {
            continue;
        }
        let Some(original) = part["text"].as_str() else {
            continue;
        };
        let cleaned = strip(original);
        if cleaned != original {
            part["text"] = cleaned.into();
            changed = true;
        }
    }
    changed
}

fn clean_reasoning_item(item: &mut Value) -> bool {
    if item["type"] != "reasoning" {
        return false;
    }
    let mut changed = false;
    for field in ["summary", "content"] {
        let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            if !part["type"]
                .as_str()
                .is_some_and(|kind| PART_TYPES.contains(&kind))
            {
                continue;
            }
            let Some(original) = part["text"].as_str() else {
                continue;
            };
            let cleaned = strip(original);
            if cleaned != original {
                part["text"] = cleaned.into();
                changed = true;
            }
        }
    }
    changed
}

fn clean_response_object(response: &mut Value) -> bool {
    if !response.is_object() {
        return false;
    }
    let mut changed = false;
    if let Some(output) = response["output"].as_array_mut() {
        for item in output {
            if clean_message_item(item) {
                changed = true;
            }
            if clean_reasoning_item(item) {
                changed = true;
            }
        }
    }
    if let Some(original) = response["output_text"].as_str() {
        let cleaned = strip(original);
        if cleaned != original {
            response["output_text"] = cleaned.into();
            changed = true;
        }
    }
    changed
}

fn sanitize_event(payload: &mut Value, state: &mut WrapperState) -> bool {
    if !payload.is_object() {
        return false;
    }
    let Some(kind) = payload["type"].as_str().map(str::to_owned) else {
        return false;
    };
    match kind.as_str() {
        "response.output_text.delta"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning_text.delta" => {
            let Some(delta) = payload["delta"].as_str().filter(|d| !d.is_empty()) else {
                return false;
            };
            let item_id = payload["item_id"].as_str().unwrap_or_default().to_owned();
            let key = if kind == "response.output_text.delta" {
                item_id
            } else {
                format!("{kind}:{item_id}")
            };
            let cleaned = state.consume_delta(&key, delta);
            if cleaned == delta {
                return false;
            }
            payload["delta"] = cleaned.into();
            true
        }
        "response.output_text.done"
        | "response.reasoning_summary_text.done"
        | "response.reasoning_text.done" => {
            let Some(original) = payload["text"].as_str().filter(|t| !t.is_empty()) else {
                return false;
            };
            let cleaned = strip(original);
            if cleaned == original {
                return false;
            }
            payload["text"] = cleaned.into();
            true
        }
        "response.content_part.added"
        | "response.content_part.done"
        | "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done" => {
            let Some(part) = payload["part"].as_object_mut() else {
                return false;
            };
            if !part
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| PART_TYPES.contains(&kind))
            {
                return false;
            }
            let Some(original) = part
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            else {
                return false;
            };
            let cleaned = strip(original);
            if cleaned == original {
                return false;
            }
            part.insert("text".into(), cleaned.into());
            true
        }
        "response.output_item.added" | "response.output_item.done" => {
            let item = &mut payload["item"];
            let message = clean_message_item(item);
            clean_reasoning_item(item) || message
        }
        _ => {
            if kind != "response.completed" {
                return false;
            }
            clean_response_object(&mut payload["response"])
        }
    }
}

pub(super) fn sanitize_route_response(value: &mut Value) -> bool {
    clean_response_object(value)
}

pub(super) fn sanitize_request_replay_counts(body: &mut Value) -> (usize, usize) {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return (0, 0);
    };
    let mut changed_items = 0usize;
    let mut changed_parts = 0usize;
    for item in input {
        if !item.is_object() {
            continue;
        }
        let kind = item.get("type").cloned();
        let kind_str = kind.as_ref().and_then(Value::as_str);
        if kind_str == Some("reasoning") {
            let mut item_changed = false;
            for field in ["summary", "content"] {
                let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else {
                    continue;
                };
                let mut parts_changed = false;
                for part in parts {
                    if !part.is_object() {
                        continue;
                    }
                    let Some(original) = part.get("text").and_then(Value::as_str) else {
                        continue;
                    };
                    let cleaned = strip(original);
                    if cleaned != original {
                        part["text"] = cleaned.into();
                        parts_changed = true;
                        changed_parts += 1;
                    }
                }
                if parts_changed {
                    item_changed = true;
                }
            }
            if item_changed {
                changed_items += 1;
            }
            continue;
        }
        let kind_is_none = kind.is_none() || kind.as_ref().is_some_and(Value::is_null);
        let role = item.get("role").and_then(Value::as_str).unwrap_or_default();
        if (kind_is_none || kind_str == Some("message")) && role.eq_ignore_ascii_case("assistant") {
            match &mut item["content"] {
                Value::String(original) => {
                    let cleaned = strip(original);
                    if &cleaned != original {
                        item["content"] = cleaned.into();
                        changed_items += 1;
                        changed_parts += 1;
                    }
                }
                Value::Array(parts) => {
                    let mut parts_changed = false;
                    for part in parts {
                        if !part.is_object()
                            || !part
                                .get("type")
                                .and_then(Value::as_str)
                                .is_some_and(|kind| {
                                    matches!(kind, "output_text" | "input_text" | "text")
                                })
                        {
                            continue;
                        }
                        let Some(original) = part.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        let cleaned = strip(original);
                        if cleaned != original {
                            part["text"] = cleaned.into();
                            parts_changed = true;
                            changed_parts += 1;
                        }
                    }
                    if parts_changed {
                        changed_items += 1;
                    }
                }
                _ => {}
            }
        }
    }
    (changed_items, changed_parts)
}

#[allow(dead_code)]
pub(super) fn sanitize_request_replay(body: &mut Value) -> bool {
    sanitize_request_replay_counts(body).0 > 0
}

pub(super) fn sanitize_frame(frame: &str, state: &mut WrapperState) -> String {
    if !frame.lines().any(|line| line.starts_with("data:")) {
        return frame.to_owned();
    }
    let mut data_lines = Vec::new();
    for line in frame.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if data_lines.is_empty() {
        return frame.to_owned();
    }
    let data = data_lines.join("\n");
    if data.trim() == "[DONE]" {
        return frame.to_owned();
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&data) else {
        return frame.to_owned();
    };
    if !sanitize_event(&mut value, state) {
        return frame.to_owned();
    }
    let encoded = value.to_string();
    let mut output = String::with_capacity(frame.len() + encoded.len());
    let mut replaced = false;
    for part in frame.split_inclusive('\n') {
        let (line, ending) = if let Some(line) = part.strip_suffix("\r\n") {
            (line, "\r\n")
        } else if let Some(line) = part.strip_suffix('\n') {
            (line, "\n")
        } else {
            (part, "")
        };
        if line.starts_with("data:") {
            if !replaced {
                output.push_str("data: ");
                output.push_str(&encoded);
                output.push_str(ending);
                replaced = true;
            }
        } else {
            output.push_str(part);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strip_removes_closed_unclosed_and_malformed_wrappers() {
        assert_eq!(
            strip("<thinking>**Weighing options**</thinking>\nThe answer is 4."),
            "**Weighing options**\nThe answer is 4."
        );
        assert_eq!(strip("<think>draft</think>answer"), "draftanswer");
        assert_eq!(strip("<budget:thinking>draft</budget:thinking>x"), "draftx");
        assert_eq!(
            strip("<thinkingThe window is open.</thinking>"),
            "The window is open."
        );
        assert_eq!(strip("<thinking[reasoning unavailable]></thinking>"), "");
        assert_eq!(
            strip("<thinking[reasoning unavailable]</thinking>\n<thinkingNow update"),
            "Now update"
        );
        assert_eq!(
            strip("Build now.</thinking>\n<thinkingNext step"),
            "Build now.\nNext step"
        );
        assert_eq!(
            strip("<thinking-out-loud>answer"),
            "<thinking-out-loud>answer"
        );
        assert_eq!(
            strip("[reasoning unavailable]The session is still running."),
            "The session is still running."
        );
        assert_eq!(
            strip("[reasoning unavailable][reasoning unavailable]\n\nNext step"),
            "Next step"
        );
        assert_eq!(strip("[reasoning unavailable]"), "");
        assert_eq!(
            strip("Keep literal [reasoning unavailable] in prose."),
            "Keep literal [reasoning unavailable] in prose."
        );
        assert_eq!(
            strip("[reasoning unavailable]<thinkingThe window is open.</thinking>"),
            "The window is open."
        );
    }

    #[test]
    fn strip_keeps_whitespace_plain_text_and_strips_analysis_and_summary() {
        assert_eq!(strip("\n  <thinking>summary"), "\n  summary");
        assert_eq!(strip("plain answer"), "plain answer");
        assert_eq!(strip("see the <thinking> tag"), "see the <thinking> tag");
        assert_eq!(
            strip("<analysis>scratch work</analysis>\n\n<summary>answer</summary>"),
            "answer"
        );
        assert_eq!(
            strip(
                "[reasoning unavailable]<analysis>scratch</analysis>\n\n<summary>answer</summary>"
            ),
            "answer"
        );
        assert_eq!(strip("<analysis>unfinished scratch"), "");
        assert_eq!(strip("<analysis>scratch</analysis>"), "");
        assert_eq!(strip("<summary>answer</summary>"), "answer");
        assert_eq!(strip("plain <summary> tag"), "plain <summary> tag");
    }

    #[test]
    fn strip_is_idempotent() {
        for sample in [
            "<thinking>draft</thinking>answer",
            "<thinkingThe window is open.</thinking>",
            "Build now.</thinking>\n<thinkingNext step",
            "[reasoning unavailable][reasoning unavailable]\n\nNext step",
            "<analysis>scratch</analysis>\n\n<summary>answer</summary>",
            "plain answer",
        ] {
            let once = strip(sample);
            assert_eq!(strip(&once), once, "not idempotent for {sample:?}");
        }
    }

    #[test]
    fn stream_filter_matches_the_finished_text_for_every_split() {
        for sample in [
            "<thinking>**Searching official sources**",
            "<thinking>**Weighing options**</thinking>\nThe answer is 4.",
            "Build now.</thinking>\n<thinkingNext step",
            "[reasoning unavailable][reasoning unavailable]\n\nNext step",
            "<analysis>scratch</analysis>\n\n<summary>answer</summary>",
        ] {
            let expected = strip(sample);
            for split in 1..sample.chars().count() {
                let byte_split = sample
                    .char_indices()
                    .nth(split)
                    .map(|(index, _)| index)
                    .unwrap();
                let mut state = WrapperState::default();
                let out = format!(
                    "{}{}",
                    state.consume_delta("item", &sample[..byte_split]),
                    state.consume_delta("item", &sample[byte_split..])
                );
                assert_eq!(out, expected, "split {split} of {sample:?}");
            }
        }
    }

    #[test]
    fn delivery_strips_a_wrapper_split_across_deltas() {
        let mut state = WrapperState::default();
        let mut event = |delta: &str| {
            let mut value =
                json!({"type":"response.output_text.delta","item_id":"item_1","delta":delta});
            sanitize_event(&mut value, &mut state);
            value["delta"].as_str().unwrap_or_default().to_owned()
        };
        let delivered = format!(
            "{}{}{}",
            event("<thin"),
            event("king>**Searching"),
            event(" official sources**")
        );
        assert_eq!(delivered, "**Searching official sources**");
    }

    #[test]
    fn reasoning_streams_are_filtered_independently_and_items_are_cleaned() {
        let mut state = WrapperState::default();
        let mut summary = json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","delta":"Build now.</think"});
        assert!(sanitize_event(&mut summary, &mut state));
        let mut next = json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","delta":"ing>\n<think"});
        assert!(sanitize_event(&mut next, &mut state));
        let mut last = json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","delta":"ingNext step"});
        assert!(sanitize_event(&mut last, &mut state));
        let joined = format!(
            "{}{}{}",
            summary["delta"].as_str().unwrap(),
            next["delta"].as_str().unwrap(),
            last["delta"].as_str().unwrap()
        );
        assert_eq!(joined, "Build now.\nNext step");

        let mut item_done = json!({
            "type":"response.output_item.done",
            "output_index":0,
            "item":{"type":"reasoning","id":"rs_split","summary":[{"type":"summary_text","text":"Build now.</thinking>"}]}
        });
        assert!(sanitize_event(&mut item_done, &mut state));
        assert_eq!(item_done["item"]["summary"][0]["text"], "Build now.");

        let mut message_done = json!({
            "type":"response.output_item.done",
            "output_index":3,
            "item":{"type":"message","id":"item_a","role":"assistant","content":[{"type":"output_text","text":"<thinking>draft</thinking>answer"}]}
        });
        assert!(sanitize_event(&mut message_done, &mut state));
        assert_eq!(message_done["item"]["id"], "item_a");
        assert_eq!(message_done["item"]["content"][0]["text"], "draftanswer");

        let mut part = json!({
            "type":"response.content_part.done",
            "part":{"type":"reasoning_text","text":"<thinking>kept</thinking>"}
        });
        assert!(sanitize_event(&mut part, &mut state));
        assert_eq!(part["part"]["text"], "kept");
    }

    #[test]
    fn completed_response_and_frame_are_cleaned_preserving_identity() {
        let mut state = WrapperState::default();
        let mut completed = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_1",
                "output_text":"<thinking>draft</thinking>answer",
                "output":[
                    {"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"<analysis>x</analysis>\n\n<summary>answer</summary>"}]},
                    {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"[reasoning unavailable]plan"}]}
                ]
            }
        });
        let frame = format!("event: response.completed\ndata: {completed}\n\n");
        let cleaned = sanitize_frame(&frame, &mut state);
        assert!(cleaned.contains("\"id\":\"resp_1\""));
        assert!(cleaned.contains("\"id\":\"msg_1\""));
        assert!(cleaned.ends_with("\n\n"));
        let value: Value =
            serde_json::from_str(cleaned.split_once("data: ").unwrap().1.trim()).unwrap();
        assert_eq!(value["response"]["output_text"], "draftanswer");
        assert_eq!(
            value["response"]["output"][0]["content"][0]["text"],
            "answer"
        );
        assert_eq!(value["response"]["output"][1]["summary"][0]["text"], "plan");
        let _ = &mut completed;
    }

    #[test]
    fn malformed_event_types_pass_through_unchanged() {
        let mut state = WrapperState::default();
        let frame = "data: {\"type\":[],\"delta\":\"kept\"}\n\n";
        assert_eq!(sanitize_frame(frame, &mut state), frame);
        let mut value = json!({"type":["response.output_text.delta"],"delta":"kept"});
        assert!(!sanitize_event(&mut value, &mut state));
        assert_eq!(value["delta"], "kept");
    }

    #[test]
    fn request_replay_cleanup_touches_only_assistant_and_reasoning_items() {
        let mut body = json!({"input":[
            {"type":"message","role":"user","content":"[reasoning unavailable]ask"},
            {"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"<thinking>draft</thinking>answer"},
                {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
            ]},
            {"type":"reasoning","summary":[{"type":"summary_text","text":"[reasoning unavailable][reasoning unavailable]\n\nNext step"}]},
            {"type":"function_call_output","call_id":"c1","output":"[reasoning unavailable]tool"}
        ]});
        assert_eq!(sanitize_request_replay_counts(&mut body), (2, 2));
        assert_eq!(body["input"][0]["content"], "[reasoning unavailable]ask");
        assert_eq!(body["input"][1]["content"][0]["text"], "draftanswer");
        assert_eq!(body["input"][1]["content"][1]["type"], "input_image");
        assert_eq!(body["input"][2]["summary"][0]["text"], "Next step");
        assert_eq!(body["input"][3]["output"], "[reasoning unavailable]tool");
        assert_eq!(sanitize_request_replay_counts(&mut body), (0, 0));
        assert!(!sanitize_request_replay(&mut body));
    }
}
