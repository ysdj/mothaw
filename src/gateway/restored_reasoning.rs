//! The `x-reasoning-included` streaming response-header fact.
//!
//! Codex reads this header once, before the first SSE event, to decide
//! whether its own token estimate must add the earlier encrypted reasoning
//! again. An adapted (Chat/Anthropic) answer replays that history as ordinary
//! messages, so the upstream reports the restored tokens in
//! `usage.input_tokens` and the client must not count them a second time.

use axum::http::HeaderMap;
use serde_json::Value;

use crate::wire::Wire;

/// Original `_chat_bridge_reasoning_included`: a Codex client replay whose
/// input carries at least one non-empty encrypted reasoning item.
pub(super) fn chat_bridge_reasoning_included(body: &Value, headers: &HeaderMap) -> bool {
    let has_encrypted_reasoning =
        body.get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("type").and_then(Value::as_str) == Some("reasoning")
                        && item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.trim().is_empty())
                })
            });
    has_encrypted_reasoning && super::generation::codex_client(headers, body)
}

/// Whether this successful streaming Responses answer covers the client's
/// restored reasoning.  The fact follows the replay, not the wire shape: a
/// native Responses answer also replays the same history and reports its
/// usage.
pub(super) fn applies(
    body: &Value,
    headers: &HeaderMap,
    client_wire: Wire,
    is_stream: bool,
) -> bool {
    client_wire == Wire::Responses && is_stream && chat_bridge_reasoning_included(body, headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn headers_with_codex_evidence() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-codex-turn-metadata", "{}".parse().unwrap());
        headers
    }

    #[test]
    fn chat_bridge_reasoning_included_requires_codex_evidence_and_encrypted_reasoning() {
        let body = json!({
            "input": [
                {"role": "user", "content": "go"},
                {"type": "reasoning", "encrypted_content": "opaque"},
            ]
        });
        assert!(chat_bridge_reasoning_included(
            &body,
            &headers_with_codex_evidence()
        ));
        assert!(!chat_bridge_reasoning_included(&body, &HeaderMap::new()));

        let blank = json!({
            "input": [{"type": "reasoning", "encrypted_content": "   "}]
        });
        assert!(!chat_bridge_reasoning_included(
            &blank,
            &headers_with_codex_evidence()
        ));

        let plain = json!({"input": [{"role": "user", "content": "go"}]});
        assert!(!chat_bridge_reasoning_included(
            &plain,
            &headers_with_codex_evidence()
        ));
    }

    #[test]
    fn applies_only_to_streaming_responses_replays() {
        let body = json!({
            "input": [{"type": "reasoning", "encrypted_content": "opaque"}]
        });
        let headers = headers_with_codex_evidence();
        assert!(applies(&body, &headers, Wire::Responses, true));
        assert!(!applies(&body, &headers, Wire::Responses, false));
        assert!(!applies(&body, &headers, Wire::Chat, true));
    }
}
