use crate::Shared;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const BLANK_SIGNATURE: &str = "";
pub(super) const REQUIREMENT_TTL_SECONDS: f64 = 6.0 * 3600.0;
pub(super) const DECLINED_TTL_SECONDS: f64 = 15.0 * 60.0;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn is_thinking_block(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("thinking")
        && block
            .get("signature")
            .and_then(Value::as_str)
            .is_some_and(|signature| !signature.is_empty())
}

pub(super) fn has_signed_thinking(body: &Value) -> bool {
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages.iter().any(|message| {
                message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|content| content.iter().any(is_thinking_block))
            })
        })
}

pub(super) fn with_blanked_thinking_signatures(body: &Value) -> Option<Value> {
    let messages = body.get("messages")?.as_array()?;
    if messages.is_empty() {
        return None;
    }
    let mut rewritten = Vec::with_capacity(messages.len());
    let mut changed = false;
    for message in messages {
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            rewritten.push(message.clone());
            continue;
        };
        let mut blocks = Vec::with_capacity(content.len());
        let mut message_changed = false;
        for block in content {
            if is_thinking_block(block) {
                let mut updated = block.clone();
                updated
                    .as_object_mut()?
                    .insert("signature".into(), json!(BLANK_SIGNATURE));
                blocks.push(updated);
                message_changed = true;
            } else {
                blocks.push(block.clone());
            }
        }
        if message_changed {
            let mut updated = message.clone();
            updated
                .as_object_mut()?
                .insert("content".into(), Value::Array(blocks));
            rewritten.push(updated);
            changed = true;
        } else {
            rewritten.push(message.clone());
        }
    }
    if !changed {
        return None;
    }
    let mut out = body.clone();
    out.as_object_mut()?
        .insert("messages".into(), Value::Array(rewritten));
    Some(out)
}

fn context_size_error(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    if text.contains("max_output_tokens")
        && ![
            "max_input_tokens",
            "input tokens",
            "prompt tokens",
            "context length",
            "context window",
            "maximum context",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return false;
    }
    [
        "maximum context length",
        "context length exceeded",
        "context window exceeded",
        "exceeds the context window",
        "exceeded context window",
        "context length limit",
        "context window limit",
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "input too long",
        "too many input tokens",
        "too many prompt tokens",
        "reduce the length of the input",
        "reduce your input",
        "tokens exceeds the model",
        "tokens exceed the model",
        "超出模型长度上限",
        "精简对话",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

pub(super) fn retry_is_worth_it(status: u16, text: &str) -> bool {
    if matches!(status, 401 | 402 | 403 | 408 | 413 | 429 | 504) {
        return false;
    }
    if serde_json::from_str::<Value>(text).is_ok_and(|body| {
        matches!(
            body["error"]["code"].as_str(),
            Some("upstream_stream_interrupted")
        )
    }) {
        return false;
    }
    if context_size_error(text) {
        return false;
    }
    if crate::thinking::required_error(status, text.as_bytes()) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    !super::trace_classifier::balance_error(&lower)
        && !super::trace_classifier::model_concurrency_limit(&lower)
        && !super::trace_classifier::upstream_relay_capacity(&lower)
        && !super::trace_classifier::upstream_queue_wait(&lower)
        && !super::trace_classifier::upstream_network_connectivity(&lower)
}

pub(super) fn state_path(app: &Shared) -> std::path::PathBuf {
    crate::runtime_store::state::deployment_cooldown_path()
        .unwrap_or_else(|| app.runtime.join("deployment-cooldowns.json"))
}

pub(super) fn requirement_key(session: &str, route_id: &str) -> Option<String> {
    crate::runtime_store::state::thinking_signature_cache_key(Some(session), route_id)
}

pub(super) fn requirement_status(app: &Shared, key: &str) -> Option<String> {
    crate::runtime_store::state::thinking_signature_requirement(&state_path(app), key, now())
        .ok()
        .flatten()
        .and_then(|entry| {
            entry
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

pub(super) fn record(app: &Shared, key: &str, unsigned: bool) -> (f64, f64, &'static str) {
    let (status, ttl) = if unsigned {
        ("unsigned", REQUIREMENT_TTL_SECONDS)
    } else {
        ("declined", DECLINED_TTL_SECONDS)
    };
    let now = now();
    let _ = crate::runtime_store::state::record_thinking_signature_requirement(
        &state_path(app),
        key,
        status,
        now,
        ttl,
    );
    (ttl, now + ttl, status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed_body() -> Value {
        json!({
            "messages":[
                {"role":"user","content":"hi"},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"hmm","signature":"sig"},
                    {"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}
                ]}
            ]
        })
    }

    #[test]
    fn only_the_signature_changes_and_rewrite_is_idempotent() {
        let body = signed_body();
        let repaired = with_blanked_thinking_signatures(&body).unwrap();
        assert_eq!(repaired["messages"][1]["content"][0]["signature"], "");
        assert_eq!(repaired["messages"][1]["content"][0]["thinking"], "hmm");
        assert_eq!(body["messages"][1]["content"][0]["signature"], "sig");
        assert!(with_blanked_thinking_signatures(&repaired).is_none());
    }

    #[test]
    fn signed_thinking_predicate_requires_nonempty_signature() {
        assert!(has_signed_thinking(&signed_body()));
        let mut body = signed_body();
        body["messages"][1]["content"][0]["signature"] = json!("");
        assert!(!has_signed_thinking(&body));
        assert!(!has_signed_thinking(
            &json!({"messages":[{"role":"user","content":"hi"}]})
        ));
    }

    #[test]
    fn retry_gate_excludes_throttles_context_and_thinking_required_refusals() {
        assert!(retry_is_worth_it(
            502,
            "Upstream request failed after retries"
        ));
        assert!(!retry_is_worth_it(429, "rate limited"));
        assert!(!retry_is_worth_it(403, "Insufficient account balance"));
        assert!(!retry_is_worth_it(402, "Payment Required"));
        assert!(!retry_is_worth_it(400, "INSUFFICIENT_BALANCE"));
        assert!(!retry_is_worth_it(400, "maximum context length exceeded"));
        assert!(!retry_is_worth_it(
            400,
            "content[].thinking must be passed back"
        ));
        assert!(!retry_is_worth_it(413, "request entity too large"));
        assert!(!retry_is_worth_it(503, "No available accounts"));
        assert!(!retry_is_worth_it(503, "upstream queued"));
        assert!(!retry_is_worth_it(504, "Upstream stream timeout"));
        assert!(!retry_is_worth_it(502, "connection reset"));
        assert!(!retry_is_worth_it(
            502,
            r#"{"error":{"type":"api_error","code":"upstream_stream_interrupted","message":"Invalid or incomplete upstream stream"}}"#
        ));
    }
}
