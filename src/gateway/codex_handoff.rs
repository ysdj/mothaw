//! Recognize a context handoff summary offered as the turn's answer.
//!
//! Ports `young_router/proxy/codex_handoff.py`: a model may end a long
//! tool-driven Codex turn with the numbered handoff it would write for
//! another model instead of the user's result.

use serde_json::Value;
use std::collections::HashSet;

pub(super) const HANDOFF_CONTINUATION_MESSAGE: &str = "The previous response was a context handoff summary written for another model, not the user's result. The task is still open: continue the original request from the work already done and return the finished result to the user. Do not answer with a handoff summary.";

const HANDOFF_SECTIONS: [&str; 9] = [
    "primary request and intent",
    "key technical concepts",
    "files and code sections",
    "errors and fixes",
    "problem solving",
    "all user messages",
    "pending tasks",
    "current work",
    "optional next step",
];
const HANDOFF_CLOSING_SECTIONS: [&str; 3] = ["current work", "pending tasks", "optional next step"];
const HANDOFF_OPENING_SECTION: &str = "primary request and intent";

const TAIL_BREAK_TYPES: [&str; 8] = [
    "function_call",
    "function_call_output",
    "custom_tool_call",
    "custom_tool_call_output",
    "local_shell_call",
    "tool_search_call",
    "tool_search_output",
    "web_search_call",
];

fn normalize_heading(line: &str) -> String {
    let text = line.trim();
    if text.is_empty() || text.chars().count() > 120 {
        return String::new();
    }
    let mut text = text;
    let hashes = text
        .chars()
        .take_while(|character| *character == '#')
        .count();
    if (1..=6).contains(&hashes) {
        text = text[hashes..].trim_start_matches([' ', '\t']);
    }
    let text = text.trim().trim_matches('*').trim();
    let mut chars = text.chars().peekable();
    let mut digits = 0usize;
    while digits < 2 {
        match chars.peek().and_then(|character| character.to_digit(10)) {
            Some(_) => {
                chars.next();
                digits += 1;
            }
            None => break,
        }
    }
    let rest: String = chars.collect();
    let rest = if digits > 0 {
        let rest = rest.trim_start_matches([' ', '\t']);
        let mut rest_chars = rest.chars();
        match rest_chars.next() {
            Some(mark) if matches!(mark, '.' | ')' | '\u{3001}' | ':' | '\u{ff1a}') => rest_chars
                .as_str()
                .trim_start_matches([' ', '\t'])
                .to_owned(),
            _ => text.to_owned(),
        }
    } else {
        text.to_owned()
    };
    let rest = rest.trim().trim_matches('*').trim();
    let rest = rest
        .trim_end_matches([':', '\u{ff1a}'])
        .trim()
        .trim_matches('*')
        .trim();
    rest.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(super) fn handoff_summary_sections(text: &str) -> HashSet<String> {
    let mut found = HashSet::new();
    if text.is_empty() {
        return found;
    }
    for line in text.lines() {
        let heading = normalize_heading(line);
        if HANDOFF_SECTIONS.contains(&heading.as_str()) {
            found.insert(heading);
        }
    }
    found
}

pub(super) fn is_context_handoff_summary(text: &str) -> bool {
    if text.trim().chars().count() < 300 {
        return false;
    }
    let sections = handoff_summary_sections(text);
    if !sections.contains(HANDOFF_OPENING_SECTION) || sections.len() < 5 {
        return false;
    }
    HANDOFF_CLOSING_SECTIONS
        .iter()
        .any(|section| sections.contains(*section))
}

pub(super) fn message_text(item: &Value) -> String {
    if let Some(text) = item["content"].as_str() {
        return text.to_owned();
    }
    let Some(content) = item["content"].as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for part in content {
        if !part.is_object() {
            continue;
        }
        let text = ["text", "input_text", "output_text"]
            .into_iter()
            .find_map(|key| {
                part.get(key)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            });
        if let Some(text) = text {
            parts.push(text);
        }
    }
    parts.join("\n")
}

pub(super) fn handoff_summary_tail_count(body: &Value) -> usize {
    let Some(items) = body["input"].as_array() else {
        return 0;
    };
    let mut count = 0;
    for item in items.iter().rev() {
        if !item.is_object() {
            continue;
        }
        let item_type = item["type"].as_str().unwrap_or_default();
        let role = item["role"].as_str().unwrap_or_default().to_lowercase();
        if TAIL_BREAK_TYPES.contains(&item_type) || role == "user" {
            break;
        }
        if role != "assistant" {
            continue;
        }
        if is_context_handoff_summary(&message_text(item)) {
            count += 1;
        }
    }
    count
}

pub(super) fn latest_user_is_goal_context(body: &Value) -> bool {
    let Some(items) = body["input"].as_array() else {
        return false;
    };
    for item in items.iter().rev() {
        if !item.is_object() {
            continue;
        }
        if !item["role"]
            .as_str()
            .is_some_and(|role| role.eq_ignore_ascii_case("user"))
        {
            continue;
        }
        let text = message_text(item);
        let text = text.trim_start();
        if !text.to_lowercase().starts_with("<codex_internal_context") {
            return false;
        }
        let Some(end) = text.find('>') else {
            return false;
        };
        return super::codex_contract::goal_context_source_in_opening_tag(&text[..=end]);
    }
    false
}

pub(super) fn handoff_continuation_checkpoint_present(body: &Value) -> bool {
    let Some(items) = body["input"].as_array() else {
        return false;
    };
    let start = items
        .iter()
        .rposition(|item| {
            item["role"]
                .as_str()
                .is_some_and(|role| role.eq_ignore_ascii_case("user"))
        })
        .map_or(0, |index| index + 1);
    items[start..].iter().any(|item| {
        item["role"]
            .as_str()
            .is_some_and(|role| role.eq_ignore_ascii_case("developer"))
            && message_text(item) == HANDOFF_CONTINUATION_MESSAGE
    })
}

pub(super) fn with_handoff_summary_contract(
    body: &mut Value,
    headers: &axum::http::HeaderMap,
) -> bool {
    if super::audio::is_codex_compaction(headers, body) {
        return false;
    }
    if latest_user_is_goal_context(body) {
        return false;
    }
    if crate::gateway::codex_contract::declared_tool_names(body).is_empty() {
        return false;
    }
    if handoff_continuation_checkpoint_present(body) {
        return false;
    }
    let Some(items) = body["input"].as_array() else {
        return false;
    };
    if items.is_empty() || handoff_summary_tail_count(body) < 1 {
        return false;
    }
    if let Some(items) = body["input"].as_array_mut() {
        items.push(serde_json::json!({
            "type":"message",
            "role":"developer",
            "content":[{"type":"input_text","text":HANDOFF_CONTINUATION_MESSAGE}]
        }));
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use serde_json::json;

    fn handoff_summary_text() -> String {
        [
            "1. Primary Request and Intent:",
            "   The user asked to clean local leftover files to free disk space.",
            "2. Key Technical Concepts:",
            "   - macOS disk usage with df and du.",
            "3. Files and Code Sections:",
            "   - work/tmp-kill-list.txt records the deletion list.",
            "4. Errors and fixes:",
            "   - Three temp directories were owned by root.",
            "5. Problem Solving:",
            "   - Deleted 582 entries under /private/tmp.",
            "6. All user messages:",
            "   - Clean up local leftover files.",
            "7. Pending Tasks:",
            "   - Clear ~/.codex/.tmp, caches and logs next.",
            "8. Current Work:",
            "   - Just finished the /private/tmp deletion.",
            "9. Optional Next Step:",
            "   - Continue with stale ~/.codex/.tmp git-* directories.",
        ]
        .join("\n")
    }

    fn request(tail: Value) -> Value {
        json!({
            "model":"default-chat",
            "stream":true,
            "input":[
                {"role":"user","content":"清理本机残留/垃圾文件以腾出空间"},
                {"type":"function_call_output","call_id":"call-delete","output":"deleted"},
                tail
            ],
            "tools":[{"type":"function","name":"exec_command"}]
        })
    }

    #[test]
    fn handoff_summary_detection_requires_the_fixed_sections() {
        let text = handoff_summary_text();
        assert!(is_context_handoff_summary(&text));
        assert!(!is_context_handoff_summary("a plain answer"));
        assert!(!is_context_handoff_summary(&text[..290]));
    }

    #[test]
    fn handoff_summary_tail_count_ignores_developer_checkpoints() {
        let handoff = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":handoff_summary_text()}]});
        let body = json!({"input":[
            {"role":"user","content":"go"},
            {"role":"developer","content":[{"type":"input_text","text":HANDOFF_CONTINUATION_MESSAGE}]},
            handoff.clone(),
            {"role":"developer","content":[{"type":"input_text","text":"router"}]},
            handoff.clone()
        ]});
        assert_eq!(handoff_summary_tail_count(&body), 2);
        let broken = json!({"input":[handoff, {"type":"function_call","call_id":"c","name":"x","arguments":"{}"}]});
        assert_eq!(handoff_summary_tail_count(&broken), 0);
    }

    #[test]
    fn goal_context_detection_matches_the_opening_tag_source() {
        let goal = json!({"input":[{"role":"user","content":"<codex_internal_context source='user_goal'>continue</codex_internal_context>"}]});
        assert!(latest_user_is_goal_context(&goal));
        let normal = json!({"input":[{"role":"user","content":"hello"}]});
        assert!(!latest_user_is_goal_context(&normal));
    }

    #[test]
    fn handoff_contract_appends_one_developer_checkpoint_and_skips_compaction() {
        let handoff = json!({"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":handoff_summary_text()}]});
        let mut body = request(handoff.clone());
        let headers = HeaderMap::new();
        assert!(with_handoff_summary_contract(&mut body, &headers));
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
        assert_eq!(body["input"][3]["role"], "developer");
        assert_eq!(
            body["input"][3]["content"][0]["text"],
            HANDOFF_CONTINUATION_MESSAGE
        );
        assert!(!with_handoff_summary_contract(&mut body, &headers));

        let mut compaction = request(handoff);
        compaction["client_metadata"] =
            json!({"x-codex-turn-metadata":"{\"request_kind\":\"compaction\"}"});
        assert!(!with_handoff_summary_contract(&mut compaction, &headers));
    }
}
