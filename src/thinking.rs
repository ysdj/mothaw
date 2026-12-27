use axum::http::HeaderMap;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Requirement {
    Required,
    Declined,
}

// Each deployment owns its own observations. A refused retry suppresses extra
// round trips briefly, while a proven repair lasts for a working session.
#[derive(Default)]
pub struct Memory(HashMap<String, (Requirement, Instant)>);

impl Memory {
    pub fn lookup(&mut self, session: &str, now: Instant) -> Option<Requirement> {
        let &(state, expires) = self.0.get(session)?;
        if now < expires {
            return Some(state);
        }
        self.0.remove(session);
        None
    }

    pub fn record(&mut self, session: &str, accepted: bool, now: Instant) {
        let (state, seconds) = if accepted {
            (Requirement::Required, 12 * 3600)
        } else {
            (Requirement::Declined, 10 * 60)
        };
        self.0.retain(|_, (_, expires)| *expires > now);
        self.0.insert(
            session.to_owned(),
            (state, now + Duration::from_secs(seconds)),
        );
    }
}

pub fn session(body: &Value, headers: &HeaderMap) -> String {
    fn is_id(key: &str) -> bool {
        let key = key.to_ascii_lowercase().replace(['-', '.'], "_");
        ["session_id", "thread_id", "conversation_id", "chat_id"]
            .iter()
            .any(|s| key.contains(s))
    }
    fn visit(value: &Value, depth: usize) -> Option<String> {
        if depth > 6 {
            return None;
        }
        match value {
            Value::Object(fields) => fields.iter().find_map(|(key, value)| {
                if is_id(key) {
                    match value {
                        Value::String(s) if !s.trim().is_empty() => {
                            return Some(s.trim().chars().take(180).collect());
                        }
                        Value::Number(n) if n.is_i64() || n.is_u64() => return Some(n.to_string()),
                        _ => {}
                    }
                }
                visit(value, depth + 1)
            }),
            Value::Array(items) => items.iter().take(20).find_map(|v| visit(v, depth + 1)),
            _ => None,
        }
    }
    visit(body, 0)
        .or_else(|| {
            headers.iter().find_map(|(key, value)| {
                if !is_id(key.as_str()) {
                    return None;
                }
                let s = value.to_str().ok()?.trim();
                (!s.is_empty()).then(|| s.chars().take(180).collect())
            })
        })
        .unwrap_or_default()
}

pub fn required_error(status: u16, body: &[u8]) -> bool {
    if status != 400 {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("content[].thinking")
        || (text.contains("thinking") && text.contains("must be passed back"))
}

pub fn forced_choice_requested(body: &Value) -> bool {
    let Some(choice) = body.get("tool_choice") else {
        return false;
    };
    match choice {
        Value::Null => false,
        Value::String(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "auto" | "none"
        ),
        Value::Object(value) => {
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            !matches!(kind.as_str(), "" | "auto" | "none")
        }
        _ => true,
    }
}

fn has_tool_compatibility_candidate(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool["type"].as_str().is_some_and(|kind| !kind.is_empty()))
        })
        || body
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    matches!(
                        item["type"].as_str(),
                        Some(
                            "additional_tools"
                                | "function_call"
                                | "function_call_output"
                                | "namespace"
                                | "custom"
                                | "tool_search"
                        )
                    )
                })
            })
}

pub fn forced_choice_error(status: u16, bytes: &[u8], body: &Value) -> bool {
    if !matches!(status, 400 | 422) || !forced_choice_requested(body) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if crate::responses_bridge::terminal_prompt_or_policy_text(&text) {
        return false;
    }
    let generic_combination = has_tool_compatibility_candidate(body)
        && [
            "请求参数组合无效",
            "invalid parameter combination",
            "invalid parameters combination",
            "invalid combination of parameters",
            "invalid request parameter combination",
        ]
        .iter()
        .any(|marker| text.contains(marker));
    if generic_combination {
        return true;
    }
    if !(text.contains("tool_choice") || text.contains("tool choice")) {
        return false;
    }
    let unsupported = [
        "unsupported",
        "not support",
        "does not support",
        "not allowed",
        "cannot force a tool",
        "invalid",
        "不支持",
        "不允许",
        "无效",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    let forced = [
        "forced tool choice",
        "force tool choice",
        "forced choice",
        "force a tool",
        "强制选择",
        "强制工具",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    let thinking_mode = ["thinking mode", "reasoning mode", "思考模式", "推理模式"]
        .iter()
        .any(|marker| text.contains(marker));
    let requests_auto = [
        "tool_choice=auto",
        "tool_choice = auto",
        "tool choice=auto",
        "tool choice = auto",
        "改用tool_choice=auto",
        "改用 tool_choice=auto",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    requests_auto
        || thinking_choice_unsupported(&text)
        || (unsupported && (forced || thinking_mode))
}

pub(crate) fn thinking_choice_unsupported(text: &str) -> bool {
    (text.contains("tool_choice") || text.contains("tool choice"))
        && (text.contains("thinking") || text.contains("reasoning"))
        && [
            "not support",
            "does not support",
            "unsupported",
            "not allowed",
            "cannot force a tool",
            "不支持",
            "不允许",
        ]
        .iter()
        .any(|marker| text.contains(marker))
}

pub fn insert(body: &mut Value) -> bool {
    let mut changed = false;
    let Some(target) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    for message in target.iter_mut() {
        if !message["role"]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case("assistant"))
        {
            continue;
        }
        let content = message.get_mut("content").and_then(Value::as_array_mut);
        let Some(content) = content else {
            continue;
        };
        let has_tool = content.iter().any(|b| {
            matches!(
                b["type"].as_str(),
                Some("tool_use" | "tool_call" | "function_call")
            )
        });
        let has_thinking = content.iter().any(|b| b["type"] == "thinking");
        if has_tool && !has_thinking {
            content.insert(0, json!({"type":"thinking","thinking":"","signature":""}));
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_tool_turns_receive_placeholder() {
        let body = json!({"messages":[{"role":"assistant","content":[{"type":"tool_use"}]},{"role":"assistant","content":[{"type":"text","text":"ok"}]}]});
        let mut value = body;
        assert!(insert(&mut value));
        assert_eq!(value["messages"][0]["content"][0]["type"], "thinking");
        assert!(!insert(&mut value));
    }
    #[test]
    fn repair_memory_expires_without_sliding_on_lookup() {
        let mut memory = Memory::default();
        let now = Instant::now();
        memory.record("required", true, now);
        memory.record("declined", false, now);
        for (session, state, ttl) in [
            ("required", Requirement::Required, 43200),
            ("declined", Requirement::Declined, 600),
        ] {
            assert_eq!(
                memory.lookup(session, now + Duration::from_secs(ttl - 1)),
                Some(state)
            );
            assert_eq!(memory.lookup(session, now + Duration::from_secs(ttl)), None);
        }
    }
    #[test]
    fn refusal_classifier_is_narrow() {
        assert!(required_error(
            400,
            b"content[].thinking must be passed back to the API"
        ));
        assert!(!required_error(400, b"context length exceeded"));
        assert!(!required_error(500, b"thinking must be passed back"));
    }
    #[test]
    fn forced_tool_choice_retry_only_matches_explicit_tool_choice_refusals() {
        let required = json!({
            "tool_choice":"required",
            "tools":[{"type":"function","name":"inspect"}]
        });
        assert!(forced_choice_requested(&required));
        assert!(forced_choice_error(
            400,
            b"thinking mode does not support this tool_choice",
            &required
        ));
        assert!(forced_choice_error(
            400,
            b"Request field tool_choice cannot force a tool while thinking is enabled. Use auto or disable thinking.",
            &required
        ));
        assert!(forced_choice_error(
            422,
            b"invalid parameter combination",
            &required
        ));
        let named = json!({
            "tool_choice":{"type":"function","name":"inspect"},
            "tools":[{"type":"function","name":"inspect"}]
        });
        assert!(forced_choice_error(
            400,
            b"Named function tool_choice is not supported when thinking is enabled",
            &named
        ));
        assert!(forced_choice_error(
            422,
            b"invalid forced tool choice",
            &required
        ));
        assert!(!forced_choice_error(
            400,
            b"content policy violation: invalid parameter combination",
            &required
        ));
        assert!(!forced_choice_error(400, b"too many tokens", &required));
        assert!(!forced_choice_requested(&json!({"tool_choice":"auto"})));
        assert!(!forced_choice_requested(
            &json!({"tool_choice":{"type":"auto"}})
        ));
    }
}
