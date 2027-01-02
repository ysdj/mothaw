//! Normalize Codex Desktop commentary and browser completion markers.

use super::codex_message_phase::{message_id, output_text_mirror};
use regex::Regex;
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

const ITEM_ADDED: &str = "response.output_item.added";
const ITEM_DONE: &str = "response.output_item.done";
const TEXT_DELTA: &str = "response.output_text.delta";
const TEXT_DONE: &str = "response.output_text.done";
const PART_ADDED: &str = "response.content_part.added";
const PART_DONE: &str = "response.content_part.done";
const BROWSER_COMPLETE: &str = "::browser-complete{title=";
const MAX_PREFIX_BYTES: usize = 256;
const MAX_PREFIX_FRAMES: usize = 64;

pub(super) fn is_browser_completion_directive(text: &str) -> bool {
    let Some(title) = text
        .trim()
        .strip_prefix(BROWSER_COMPLETE)
        .and_then(|value| value.strip_suffix('}'))
    else {
        return false;
    };
    serde_json::from_str::<String>(title).is_ok_and(|value| !value.trim().is_empty())
}

enum Prefix {
    Pending,
    BrowserCandidate,
    Browser(usize),
    Unindented,
    Other,
    Prose(usize),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frames(phase: &str, deltas: &[&str], snapshot: &str, interrupt: bool) -> Vec<Value> {
        let mut frames = vec![
            json!({"type":ITEM_ADDED,"item":{"id":"msg","type":"message","role":"assistant","phase":phase,"content":[]}}),
            json!({"type":PART_ADDED,"item_id":"msg","content_index":0,"part":{"type":"output_text","text":""}}),
        ];
        for (index, delta) in deltas.iter().enumerate() {
            frames.push(json!({"type":TEXT_DELTA,"item_id":"msg","content_index":0,"delta":delta}));
            if index == 0 && interrupt {
                frames.push(json!({"type":"response.reasoning_summary_text.delta","item_id":"rs","delta":"Checking"}));
            }
        }
        let part = json!({"type":"output_text","text":snapshot});
        let item =
            json!({"id":"msg","type":"message","role":"assistant","phase":phase,"content":[part]});
        frames.extend([
            json!({"type":TEXT_DONE,"item_id":"msg","content_index":0,"text":snapshot}),
            json!({"type":PART_DONE,"item_id":"msg","content_index":0,"part":part}),
            json!({"type":ITEM_DONE,"item":item}),
            json!({"type":"response.completed","response":{"output":[item],"output_text":snapshot}}),
        ]);
        for (index, frame) in frames.iter_mut().enumerate() {
            frame["sequence_number"] = index.into();
        }
        frames
    }

    fn delivered(frames: Vec<Value>) -> Vec<Value> {
        let mut stream = CommentaryIndent::default();
        let mut output: Vec<_> = frames
            .into_iter()
            .flat_map(|frame| stream.feed(frame))
            .collect();
        output.extend(stream.finish());
        output
    }

    #[test]
    fn snapshots_and_deltas_agree_when_only_snapshots_are_indented() {
        let prose = "远端输入被截断，我会检查设置。";
        let incoming = frames("commentary", &[prose], &format!("    {prose}"), false);
        assert_eq!(
            delivered(incoming),
            frames("commentary", &[prose], prose, false)
        );
    }

    #[test]
    fn indented_progress_handles_chinese_punctuation_and_inline_code() {
        for prose in [
            "我定位到一条会放大闪烁的路径：窗口会短暂消失。",
            "已检查“窗口切换”的行为。",
            "我先核对 \x60status\x60 的结果，再检查日志。",
            "下一步（本地验证）会检查显示效果。",
        ] {
            let raw = format!("      {prose}");
            let chunks: Vec<_> = raw
                .char_indices()
                .map(|(i, c)| &raw[i..i + c.len_utf8()])
                .collect();
            let incoming = frames("commentary", &chunks, &raw, false);
            let mut expected = chunks;
            expected[..6].fill("");
            assert!(delivered(incoming) == frames("commentary", &expected, prose, false));
            let snapshots = frames("commentary", &[prose], &raw, false);
            assert!(delivered(snapshots) == frames("commentary", &[prose], prose, false));
        }
    }

    #[test]
    fn close_can_resolve_the_held_prefix() {
        let prefix = "远端输入被截断";
        let prose = format!("{prefix}，我会检查设置。");
        let incoming = frames(
            "commentary",
            &["    ", prefix],
            &format!("    {prose}"),
            false,
        );
        assert_eq!(
            delivered(incoming),
            frames("commentary", &["", prefix], &prose, false)
        );
    }

    #[test]
    fn preserves_final_answers_and_code() {
        for (phase, text) in [
            ("final_answer", "    远端输入被截断，我会检查设置。"),
            ("commentary", "    结果 = 函数(输入值，第二个参数)"),
            ("commentary", r#"      更新窗口("提示：重新加载。")"#),
            ("commentary", "      说明 = \x60状态：待检查\x60"),
            (
                "commentary",
                "      \x60\x60\x60text\n进度：加载。\n      \x60\x60\x60",
            ),
            (
                "commentary",
                "    # 代码示例，说明参数的作用。\n    check()",
            ),
            (
                "commentary",
                "\x60\x60\x60text\n    远端输入被截断，我会检查设置。\n\x60\x60\x60",
            ),
        ] {
            let incoming = frames(phase, &[text], text, false);
            assert_eq!(delivered(incoming.clone()), incoming);
        }
    }

    #[test]
    fn unindents_a_standalone_browser_completion_across_deltas() {
        let directive = r#"::browser-complete{title="Checked the local page"}"#;
        for spaces in [" ", "  ", "   ", "    "] {
            let snapshot = format!("{spaces}{directive}");
            let (first, rest) = directive.split_at(11);
            let incoming = frames("commentary", &[spaces, first, rest], &snapshot, false);
            let output = delivered(incoming);
            let deltas: String = output
                .iter()
                .filter(|frame| frame["type"] == TEXT_DELTA)
                .filter_map(|frame| frame["delta"].as_str())
                .collect();
            assert_eq!(deltas, directive);
            let terminal = output
                .iter()
                .find(|frame| frame["type"] == "response.completed")
                .unwrap();
            assert_eq!(
                terminal["response"]["output"][0]["content"][0]["text"],
                directive
            );
        }
    }

    #[test]
    fn preserves_browser_completion_examples_and_invalid_titles() {
        let directive = r#"::browser-complete{title="Checked the local page"}"#;
        for (phase, text) in [
            ("final_answer", format!(" {directive}")),
            ("commentary", format!(" {directive}\nAn example.")),
            ("commentary", format!("    {directive}\n    example()")),
            ("commentary", format!("Example: {directive}")),
            (
                "commentary",
                format!("\x60\x60\x60text\n {directive}\n\x60\x60\x60"),
            ),
            (
                "commentary",
                r#" ::browser-complete{title="  "}"#.to_owned(),
            ),
        ] {
            let incoming = frames(phase, &[&text], &text, false);
            assert_eq!(delivered(incoming.clone()), incoming);
        }

        let text = format!(" {directive}");
        let mut multipart = frames("commentary", &[&text], &text, false);
        multipart.insert(
            5,
            json!({
                "type": PART_ADDED, "item_id": "msg", "content_index": 1,
                "part": {"type":"output_text", "text":"An example."}
            }),
        );
        assert_eq!(delivered(multipart.clone()), multipart);
    }

    #[test]
    fn preserves_a_standalone_browser_completion_directive() {
        let directive = r#"::browser-complete{title="Checked the local page"}"#;
        let incoming = frames("commentary", &[directive], directive, false);
        assert_eq!(delivered(incoming.clone()), incoming);
    }

    #[test]
    fn interruption_or_buffer_limit_keeps_stream_and_snapshots_unchanged() {
        let prose = "    远端输入被截断，我会检查设置。";
        let fragmented = frames("commentary", &["    ", &prose[4..]], prose, true);
        assert_eq!(delivered(fragmented.clone()), fragmented);

        let mut deltas = vec![""; MAX_PREFIX_FRAMES];
        deltas[0] = "    ";
        deltas.push(&prose[4..]);
        let fragmented = frames("commentary", &deltas, prose, false);
        assert_eq!(delivered(fragmented.clone()), fragmented);

        let prefix = format!("    {}", "字".repeat(MAX_PREFIX_BYTES / 3));
        let text = format!("{prefix}，继续检查。");
        let fragmented = frames("commentary", &[&prefix, "，继续检查。"], &text, false);
        assert_eq!(delivered(fragmented.clone()), fragmented);
    }
}

fn classify(text: &str) -> Prefix {
    let body = text.trim_start_matches(' ');
    let indent = text.len() - body.len();
    if indent >= MAX_PREFIX_BYTES {
        return Prefix::Other;
    }
    if body.is_empty() {
        return Prefix::Pending;
    }
    if BROWSER_COMPLETE.starts_with(body) || body.starts_with(BROWSER_COMPLETE) {
        return Prefix::BrowserCandidate;
    }
    if indent < 4 {
        return if body.starts_with(['\t', '\r', '\n']) {
            Prefix::Other
        } else {
            Prefix::Unindented
        };
    }

    // Look for punctuation after Chinese text, outside inline code. ASCII syntax
    // before that boundary can be an indented code sample, so keep it intact.
    static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{P}").unwrap());
    let mut han = false;
    let mut inline_code = false;
    for (index, ch) in body.char_indices() {
        if indent + index + ch.len_utf8() > MAX_PREFIX_BYTES {
            return Prefix::Other;
        }
        if han && ch == '`' {
            inline_code = !inline_code;
            continue;
        }
        if inline_code && !matches!(ch, '\r' | '\n') {
            continue;
        }
        if ch.is_alphanumeric() || ch == ' ' {
            han |= matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}');
            continue;
        }
        return if han && !ch.is_ascii() && PUNCTUATION.is_match(&body[index..]) {
            Prefix::Prose(indent)
        } else {
            Prefix::Other
        };
    }
    Prefix::Pending
}

fn browser_indent(text: &str) -> Option<usize> {
    let body = text.trim_start_matches(' ');
    let indent = text.len() - body.len();
    let title = body
        .trim_end()
        .strip_prefix(BROWSER_COMPLETE)?
        .strip_suffix('}')?;
    if !title.starts_with('"') || title.contains(['\r', '\n']) {
        return None;
    }
    let title = serde_json::from_str::<String>(title).ok()?;
    (!title.trim().is_empty()).then_some(indent)
}

#[derive(Clone, Copy)]
enum Treatment {
    // A snapshot can carry the indent even when the deltas did not.
    CheckSnapshot,
    Preserve,
    RemoveIndent(usize),
    Browser(usize),
}

impl Treatment {
    fn indent(self, text: &str) -> usize {
        match self {
            Self::Preserve => 0,
            Self::CheckSnapshot => match classify(text) {
                Prefix::Prose(indent) => indent,
                _ => 0,
            },
            Self::RemoveIndent(_) => {
                let indent = text.len() - text.trim_start_matches(' ').len();
                if indent >= 4 { indent } else { 0 }
            }
            Self::Browser(_) => browser_indent(text).unwrap_or_default(),
        }
    }

    fn apply(self, value: &mut Value) -> usize {
        let Some(text) = value.as_str() else { return 0 };
        let indent = self.indent(text);
        if indent > 0 {
            *value = text[indent..].into();
        }
        indent
    }
}

fn part_text(part: &Value) -> Option<&str> {
    (part["type"] == "output_text").then_some(())?;
    part["text"].as_str()
}

fn item_text(item: &Value) -> Option<&str> {
    let content = &item["content"];
    content
        .as_str()
        .or_else(|| part_text(content.as_array()?.first()?))
}

fn shift_annotation(annotation: &mut Value, indent: usize) {
    for key in ["start_index", "end_index"] {
        if let Some(value) = annotation.get_mut(key)
            && let Some(index) = value.as_u64()
        {
            *value = index.saturating_sub(indent as u64).into();
        }
    }
}

fn normalize_part(part: &mut Value, treatment: Treatment) {
    if part["type"] == "output_text"
        && let Some(text) = part.get_mut("text")
    {
        let indent = treatment.apply(text);
        if indent > 0
            && let Some(annotations) = part.get_mut("annotations").and_then(Value::as_array_mut)
        {
            for annotation in annotations {
                shift_annotation(annotation, indent);
            }
        }
    }
}

fn normalize_item(item: &mut Value, treatment: Treatment) {
    if let Some(content) = item.get_mut("content") {
        if content.is_string() {
            treatment.apply(content);
        } else if let Some(part) = content.as_array_mut().and_then(|parts| parts.first_mut()) {
            normalize_part(part, treatment);
        }
    }
}

#[derive(Default)]
struct Opening {
    id: String,
    prefix: String,
    deltas: Vec<Value>,
    snapshots: Vec<Value>,
}

#[derive(Default)]
pub(super) struct CommentaryIndent {
    treatments: HashMap<String, Treatment>,
    opening: Option<Opening>,
}

impl CommentaryIndent {
    fn feed_delta(&mut self, mut opening: Opening, frame: Value) -> Vec<Value> {
        let Some(delta) = frame["delta"].as_str() else {
            let mut output = self.settle(opening, Prefix::Other);
            output.push(frame);
            return output;
        };
        let end =
            delta.floor_char_boundary((MAX_PREFIX_BYTES - opening.prefix.len()).min(delta.len()));
        opening.prefix.push_str(&delta[..end]);
        let complete = end == delta.len();
        opening.deltas.push(frame);
        let prefix = classify(&opening.prefix);
        if matches!(prefix, Prefix::Pending | Prefix::BrowserCandidate)
            && complete
            && opening.prefix.len() < MAX_PREFIX_BYTES
            && opening.deltas.len() < MAX_PREFIX_FRAMES
        {
            self.opening = Some(opening);
            return Vec::new();
        }
        self.settle(opening, prefix)
    }

    fn settle(&mut self, mut opening: Opening, prefix: Prefix) -> Vec<Value> {
        let treatment = match prefix {
            Prefix::Prose(indent) => Treatment::RemoveIndent(indent),
            Prefix::Browser(indent) => Treatment::Browser(indent),
            Prefix::Unindented => Treatment::CheckSnapshot,
            Prefix::Pending if opening.prefix.is_empty() => Treatment::CheckSnapshot,
            _ => Treatment::Preserve,
        };
        if let Treatment::RemoveIndent(indent) | Treatment::Browser(indent) = treatment {
            let mut remaining = indent;
            for frame in &mut opening.deltas {
                if remaining == 0 {
                    break;
                }
                let delta = frame["delta"].as_str().unwrap_or_default();
                let remove = remaining.min(delta.len());
                if remove > 0 {
                    frame["delta"] = delta[remove..].into();
                    remaining -= remove;
                }
            }
        }
        for mut frame in opening.snapshots {
            if frame["type"] == PART_DONE {
                normalize_part(&mut frame["part"], treatment);
            } else {
                treatment.apply(&mut frame["text"]);
            }
            opening.deltas.push(frame);
        }
        self.treatments.insert(opening.id, treatment);
        opening.deltas
    }

    fn treatment(&self, item: &Value) -> Option<Treatment> {
        let observed = self.treatments.get(message_id(item)?).copied();
        match item["phase"].as_str() {
            Some("commentary") => observed.or(Some(Treatment::CheckSnapshot)),
            None => observed,
            _ => None,
        }
    }

    fn normalize_response(&self, response: &mut Value) {
        let Some(output) = response["output"].as_array() else {
            return;
        };
        if !output.iter().any(|item| {
            self.treatment(item)
                .zip(item_text(item))
                .is_some_and(|(treatment, text)| treatment.indent(text) > 0)
        }) {
            return;
        }
        let exact_mirror = response["output_text"]
            .as_str()
            .is_some_and(|mirror| mirror == output_text_mirror(output));
        let output = response["output"].as_array_mut().unwrap();
        for item in output.iter_mut() {
            if let Some(treatment) = self.treatment(item) {
                normalize_item(item, treatment);
            }
        }
        if exact_mirror {
            response["output_text"] = output_text_mirror(output).into();
        }
    }

    pub(super) fn feed(&mut self, mut frame: Value) -> Vec<Value> {
        let kind = frame["type"].as_str().unwrap_or_default();
        let first_part = frame.get("content_index").is_none_or(|index| index == 0);
        let mut output = Vec::new();
        if let Some(mut opening) = self.opening.take() {
            let matches_part = first_part && frame["item_id"].as_str() == Some(opening.id.as_str());
            if matches_part && kind == TEXT_DELTA {
                return self.feed_delta(opening, frame);
            }
            if matches_part
                && kind == PART_ADDED
                && part_text(&frame["part"]) == Some("")
                && opening.deltas.is_empty()
            {
                self.opening = Some(opening);
                return vec![frame];
            }
            let closing_text = match kind {
                TEXT_DONE if matches_part => frame["text"].as_str(),
                PART_DONE if matches_part => part_text(&frame["part"]),
                ITEM_DONE if message_id(&frame["item"]) == Some(opening.id.as_str()) => {
                    item_text(&frame["item"])
                }
                _ => None,
            };
            let closing_text = closing_text.filter(|text| text.starts_with(&opening.prefix));
            let mut prefix = closing_text.map_or(Prefix::Pending, classify);
            if let Some(indent) = closing_text.and_then(browser_indent) {
                if matches!(kind, TEXT_DONE | PART_DONE) && opening.snapshots.len() < 2 {
                    // Wait for the item to close so a directive followed by another part stays text.
                    opening.snapshots.push(frame);
                    self.opening = Some(opening);
                    return Vec::new();
                }
                if kind == ITEM_DONE
                    && frame["item"]["phase"]
                        .as_str()
                        .is_none_or(|phase| phase == "commentary")
                    && frame["item"]["content"]
                        .as_array()
                        .is_none_or(|parts| parts.len() == 1)
                {
                    prefix = Prefix::Browser(indent);
                }
            }
            output = self.settle(opening, prefix);
        }

        match kind {
            ITEM_ADDED if frame["item"]["phase"] == "commentary" => {
                if let Some(id) = message_id(&frame["item"]) {
                    if item_text(&frame["item"]).is_none_or(str::is_empty) {
                        self.opening = Some(Opening {
                            id: id.to_owned(),
                            ..Opening::default()
                        });
                    } else {
                        self.treatments.insert(id.to_owned(), Treatment::Preserve);
                    }
                }
            }
            ITEM_DONE => {
                if let Some(treatment) = self.treatment(&frame["item"]) {
                    normalize_item(&mut frame["item"], treatment);
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                if let Some(response) = frame.get_mut("response") {
                    self.normalize_response(response);
                }
            }
            _ if first_part => {
                if let Some(id) = frame["item_id"].as_str()
                    && let Some(&treatment) = self.treatments.get(id)
                {
                    match kind {
                        PART_ADDED
                            if part_text(&frame["part"]).is_some_and(|text| !text.is_empty()) =>
                        {
                            self.treatments.insert(id.to_owned(), Treatment::Preserve);
                        }
                        PART_DONE => normalize_part(&mut frame["part"], treatment),
                        TEXT_DONE => {
                            if let Some(text) = frame.get_mut("text") {
                                treatment.apply(text);
                            }
                        }
                        "response.output_text.annotation.added" => {
                            if let Treatment::RemoveIndent(indent) = treatment
                                && let Some(annotation) = frame.get_mut("annotation")
                            {
                                shift_annotation(annotation, indent);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        output.push(frame);
        output
    }

    pub(super) fn finish(&mut self) -> Vec<Value> {
        self.opening
            .take()
            .map_or_else(Vec::new, |opening| self.settle(opening, Prefix::Pending))
    }
}
