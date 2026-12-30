//! HTTP-response wording classifier for the original `_trace_exception`.
//!
//! The Python proxy classifies Python exceptions; the Rust gateway keeps the
//! HTTP status and response body.  These branches port the text/status
//! classifiers that the original applies before the generic status buckets,
//! keeping its order so one refusal cannot be labelled by a broader later
//! phrase match.

use regex::Regex;
use std::sync::OnceLock;

use super::trace_details::{
    IMAGE_GENERATION_TOOL_ALL_DEPLOYMENTS_UNSUPPORTED_REASON,
    IMAGE_GENERATION_TOOL_RUNTIME_FALLBACK_REASON, context_size_error,
    image_parameter_or_capability_bad_request, request_body_size_rejection,
};

fn contains_any(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

fn word_boundary(text: &str, start: usize, end: usize) -> bool {
    let left = start == 0
        || !text[..start]
            .chars()
            .next_back()
            .is_some_and(|character| character.is_alphanumeric() || character == '_');
    let right = end >= text.len()
        || !text[end..]
            .chars()
            .next()
            .is_some_and(|character| character.is_alphanumeric() || character == '_');
    left && right
}

fn has_word_phrase(text: &str, phrase: &str) -> bool {
    let mut offset = 0;
    while let Some(index) = text[offset..].find(phrase) {
        let start = offset + index;
        let end = start + phrase.len();
        if word_boundary(text, start, end) {
            return true;
        }
        offset = end;
    }
    false
}

const CONTENT_SAFEGUARD_REFUSAL_TEXT_MARKERS: &[&str] = &[
    "内容政策",
    "内容安全",
    "安全策略",
    "相似性",
    "防护限制",
    "违反政策",
    "不符合政策",
    "违规内容",
];

fn terminal_prompt_or_policy(status: u16, lower: &str) -> bool {
    status >= 400
        && (crate::responses_bridge::terminal_prompt_or_policy_text(lower)
            || contains_any(lower, CONTENT_SAFEGUARD_REFUSAL_TEXT_MARKERS))
}

pub(super) fn no_deployments_available(lower: &str) -> bool {
    lower.contains("no deployments available")
        || lower.contains("no healthy deployment")
        || (lower.contains("available model group fallbacks=none") && lower.contains("deployment"))
}

pub(super) fn model_concurrency_limit(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "route concurrency limit reached",
            "model concurrency limit reached",
        ],
    )
}

pub(super) fn upstream_relay_capacity(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "暂无可用渠道",
            "no available channel",
            "no channels available",
            "channel exhausted",
            "channels exhausted",
            "all channels are busy",
            "all available accounts exhausted",
            "all accounts exhausted",
            "no available accounts",
        ],
    )
}

pub(super) fn upstream_channel_refused(lower: &str) -> bool {
    let opaque_upstream_refusal = serde_json::from_str::<serde_json::Value>(lower)
        .ok()
        .and_then(|body| body["error"]["message"].as_str().map(str::to_owned))
        .is_some_and(|message| message.trim() == "upstream error: 400");
    opaque_upstream_refusal
        || contains_any(
            lower,
            &[
                "upstream access forbidden",
                "upstream authentication failed",
            ],
        )
}

pub(super) fn upstream_queue_wait(lower: &str) -> bool {
    if lower.contains("upstream queued") {
        return true;
    }
    contains_any(lower, &["isqueued"])
        && contains_any(lower, &["retryafterseconds", "queuecount", "queuetype"])
}

fn upstream_session_rejected(lower: &str) -> bool {
    if upstream_queue_wait(lower) {
        return false;
    }
    contains_any(
        lower,
        &[
            "http 401",
            "http 403",
            "401 authorization required",
            "403 forbidden",
            "invalid_api_key",
            "invalid api key",
        ],
    )
}

pub(super) fn upstream_account_restricted(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "账号存在异常行为",
            "账户存在异常行为",
            "账号已被限制",
            "账号被限制使用",
            "账户已被限制",
            "account has been restricted",
            "account is restricted",
            "account has been suspended",
            "account is suspended",
            "account has been banned",
            "account is banned",
            "account is disabled",
        ],
    )
}

pub(super) fn upstream_client_version_rejected(lower: &str) -> bool {
    if !contains_any(
        lower,
        &[
            "or newer is required",
            "version is required",
            "update the claude desktop app",
            "update your claude",
            "client version is too old",
            "client is out of date",
        ],
    ) {
        return false;
    }
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(
                r"\b(?:claude code|claude-code|claude cli|claude desktop|codex)\b[^\n]{0,80}\b(?:does not support|doesn't support|is too old|not supported)",
            )
            .expect("valid client-version rejection pattern")
        })
        .is_match(lower)
}

pub(super) fn upstream_model_unpriced(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "has not been priced by the administrator",
            "price not configured",
            "价格尚未由管理员配置",
            "的价格未配置",
        ],
    )
}

pub(super) fn upstream_model_unavailable(status: u16, lower: &str) -> bool {
    status == 400 && lower.contains("the requested model is currently unavailable")
}

fn thinking_tool_choice_unsupported(status: u16, lower: &str, terminal: bool) -> bool {
    matches!(status, 400 | 422) && !terminal && crate::thinking::thinking_choice_unsupported(lower)
}

fn reasoning_effort_unsupported(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "invalid requested reasoning effort",
            "effort has invalid value",
        ],
    )
}

pub(super) fn upstream_tool_history_rejected(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "工具记录不完整",
            "工具调用记录不完整",
            "工具记录缺失",
            "tool records are incomplete",
            "tool call history is incomplete",
            "incomplete tool call history",
            "tool calls and tool results do not match",
            "tool_calls and tool_results do not match",
            "orphaned tool_result",
            "orphaned tool_use",
            "unexpected `tool_use_id` found in `tool_result`",
            "unexpected tool_use_id found in tool_result",
            "each `tool_use` block must have a corresponding `tool_result` block",
            "each `tool_result` block must have a corresponding `tool_use` block",
            "no tool call found for function call output",
            "no tool output found for tool call",
            "no tool output found for function call",
            "no tool result found for tool call",
            "no tool result found for function call",
            "tool_use ids were found without tool_result blocks",
            "tool_result blocks were found without tool_use blocks",
            "duplicate tool_use id",
        ],
    )
}

fn upstream_request_field_rejected(status: u16, lower: &str) -> bool {
    if !matches!(status, 400 | 422 | 502) {
        return false;
    }
    if matches!(status, 400 | 422)
        && crate::responses_bridge::is_responses_input_shape_unsupported(status, lower.as_bytes())
    {
        return true;
    }
    if contains_any(lower, &["tool names must be unique", "duplicate tool name"]) {
        return true;
    }
    if contains_any(
        lower,
        &[
            "deferred tools require",
            "tools.defer_loading",
            "tools.tool_search",
        ],
    ) {
        return true;
    }
    if !contains_any(
        lower,
        &[
            "extra inputs are not permitted",
            "extra_forbidden",
            "unexpected keyword",
            "unexpected argument",
            "unexpected field",
            "unknown field",
            "unrecognized field",
            "additional properties are not allowed",
            "additional_properties_not_allowed",
            "not permitted",
        ],
    ) {
        return false;
    }
    contains_any(
        lower,
        &[
            "extra_body",
            "litellm_params",
            "_young_router_",
            "client_metadata",
            "prompt_cache_key",
            "web_search_options",
        ],
    )
}

fn upstream_deployment_failover(status: u16, lower: &str, terminal: bool) -> bool {
    if terminal {
        return false;
    }
    if matches!(status, 401 | 402 | 403) {
        return true;
    }
    ssl_verification_error(lower) || balance_error(lower)
}

pub(super) fn ssl_verification_error(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "ssl: certificate_verify_failed",
            "certificate_verify_failed",
            "ssl certificate verify failed",
            "certificate verify failed",
            "certificate verification failed",
            "ssl verification failed",
            "ssl verify failed",
            "sslcertverificationerror",
            "unable to get local issuer certificate",
            "self signed certificate",
            "self-signed certificate",
            "hostname mismatch",
            "certificate has expired",
            "tlsv1 alert unknown ca",
        ],
    )
}

pub(super) fn balance_error(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "insufficient_balance",
            "insufficient account balance",
            "insufficient balance",
            "account balance is insufficient",
            "not enough credits",
            "insufficient credits",
            "credit balance",
            "out of credits",
            "quota exceeded",
            "insufficient_quota",
            "insufficient_user_quota",
            "insufficient quota",
            "额度不足",
            "余额不足",
            "预扣费额度失败",
            "扣费额度失败",
            "用户剩余额度",
            "剩余额度不足",
            "无可用额度",
            "额度已用完",
        ],
    )
}

fn upstream_gateway_bad_request(status: u16, lower: &str) -> bool {
    if status != 400 || !contains_any(lower, &["<html", "400 bad request", "nginx"]) {
        return false;
    }
    if lower.contains("openaiexception") || lower.contains("openai exception") {
        return true;
    }
    lower.contains("received model group=")
        && lower.contains("available model group fallbacks=none")
}

pub(super) fn upstream_request_body_capacity(status: u16, lower: &str) -> bool {
    matches!(status, 400 | 413) && lower.contains("request body storage capacity exhausted")
}

fn upstream_input_modality_unsupported(status: u16, lower: &str) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    const MARKERS: &[&str] = &[
        "本站只收文本",
        "仅支持文本输入",
        "只支持文本输入",
        "不支持图片输入",
        "不支持图像输入",
        "only accepts text input",
        "only supports text input",
        "only text input is supported",
        "image input is not supported",
        "does not support image input",
        "unsupported image input",
        "no endpoints found that support image input",
    ];
    if contains_any(lower, MARKERS) {
        return true;
    }
    serde_json::from_str::<serde_json::Value>(lower)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_ascii_lowercase)
        })
        .is_some_and(|message| contains_any(&message, MARKERS))
}

fn upstream_deployment_compatible_bad_request(status: u16, bytes: &[u8], lower: &str) -> bool {
    if status != 400
        || super::reasoning_replay::is_contract_error(status, bytes)
        || crate::responses_bridge::is_responses_schema_unsupported(status, bytes)
        || lower.contains("the requested model is currently unavailable")
        || upstream_client_version_rejected(lower)
    {
        return false;
    }
    if contains_any(
        lower,
        &[
            "unknown tool type",
            "unsupported tool type",
            "invalid tool type",
        ],
    ) {
        return false;
    }
    if !lower.contains("openaiexception") && !lower.contains("openai exception") {
        return false;
    }
    let auth_or_policy = contains_any(
        lower,
        &[
            "authentication",
            "api key",
            "permission",
            "policy",
            "content_policy",
            "content policy",
            "insufficient_quota",
            "quota",
        ],
    );
    if lower.contains("bad_response_status_code") {
        return !auth_or_policy;
    }
    lower.contains("invalid_request_error") && !auth_or_policy
}

pub(super) fn upstream_truncated_stream(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "response payload is not completed",
            "not enough data to satisfy transfer length",
            "not enough data to satisfy content length",
            "transferencodingerror",
            "contentlengtherror",
            "incomplete chunked read",
            "peer closed connection without sending complete message body",
            "end of file before message length reached",
        ],
    )
}

pub(super) fn upstream_network_connectivity(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "api connection error",
            "apiconnectionerror",
            "connecterror",
            "error sending request",
            "error sending a request",
            "cannot connect to host",
            "failed to connect",
            "connection refused",
            "connection reset",
            "connection aborted",
            "connection closed",
            "connection lost",
            "server disconnected",
            "network is unreachable",
            "network unreachable",
            "no route to host",
            "temporary failure in name resolution",
            "name or service not known",
            "nodename nor servname provided",
        ],
    )
}

fn upstream_body_read_failed(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "peer closed connection",
            "incomplete read",
            "chunked encoding error",
        ],
    )
}

pub(super) fn upstream_http_route_error(status: u16, lower: &str) -> bool {
    if status < 400 || matches!(status, 400 | 409 | 422) {
        return false;
    }
    if status == 404 && has_word_phrase(lower, "not found") {
        let route_context = contains_any(
            lower,
            &[
                "account",
                "api",
                "channel",
                "deployment",
                "endpoint",
                "model",
                "provider",
                "resource",
                "route",
            ],
        );
        if !route_context {
            return false;
        }
    }
    true
}

pub(super) fn upstream_temporary_text(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "high demand",
            "temporarily unavailable",
            "temporary unavailable",
            "overloaded",
            "selected model is at capacity",
            "model is at capacity",
            "server is at capacity",
            "service is at capacity",
            "capacity reached",
            "concurrency limit",
            "rate limit",
            "retry later",
            "try again later",
            "too many requests",
        ],
    )
}

pub(super) fn trace_reason(status: u16, bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    let lower = raw.to_ascii_lowercase();
    if super::reasoning_replay::is_local_gateway_auth_rejection(bytes) {
        return "local-gateway-auth-rejected".to_owned();
    }
    // These two reasons live on Python exception attributes; Rust carries the
    // same verdict as the synthetic sentence, so recognise it before the
    // ordinary status branches.
    if lower
        .contains("all configured deployments for this model rejected the image_generation tool")
    {
        return IMAGE_GENERATION_TOOL_ALL_DEPLOYMENTS_UNSUPPORTED_REASON.to_owned();
    }
    if no_deployments_available(&lower) {
        return "no-available-deployment".to_owned();
    }
    if model_concurrency_limit(&lower) {
        return "model-concurrency-limit".to_owned();
    }
    let terminal = terminal_prompt_or_policy(status, &lower);
    if terminal {
        return "terminal-prompt-or-policy".to_owned();
    }
    if upstream_relay_capacity(&lower) {
        return if super::fingerprint::demands(bytes) {
            "upstream-client-identity-required".to_owned()
        } else {
            "upstream-relay-capacity".to_owned()
        };
    }
    if upstream_channel_refused(&lower) {
        return "upstream-channel-refused".to_owned();
    }
    if upstream_queue_wait(&lower) {
        return "upstream-queued".to_owned();
    }
    if upstream_session_rejected(&lower) {
        return "upstream-session-rejected".to_owned();
    }
    if upstream_account_restricted(&lower) {
        return "upstream-account-restricted".to_owned();
    }
    if upstream_client_version_rejected(&lower) {
        return "upstream-client-version-rejected".to_owned();
    }
    if upstream_model_unpriced(&lower) {
        return "upstream-model-unpriced".to_owned();
    }
    if upstream_model_unavailable(status, &lower) {
        return "upstream-model-unavailable".to_owned();
    }
    if thinking_tool_choice_unsupported(status, &lower, terminal) {
        return "thinking-tool-choice-refused".to_owned();
    }
    if reasoning_effort_unsupported(&lower) {
        return "reasoning-effort-unsupported".to_owned();
    }
    if super::output_token_cap::refusal_cap(&raw).is_some() {
        return "upstream-max-tokens-cap".to_owned();
    }
    if upstream_tool_history_rejected(&lower) {
        return "upstream-tool-history-rejected".to_owned();
    }
    if super::reasoning_replay::is_encrypted_replay_refused(status, bytes) {
        return "encrypted-replay-refused".to_owned();
    }
    if upstream_request_field_rejected(status, &lower) {
        return "upstream-request-field-rejected".to_owned();
    }
    if lower.contains("image_generation runtime fallback") {
        return IMAGE_GENERATION_TOOL_RUNTIME_FALLBACK_REASON.to_owned();
    }
    if upstream_deployment_failover(status, &lower, terminal) {
        return "upstream-auth-or-balance".to_owned();
    }
    if upstream_gateway_bad_request(status, &lower) {
        return "upstream-gateway-bad-request".to_owned();
    }
    if upstream_request_body_capacity(status, &lower) {
        return "upstream-request-body-capacity".to_owned();
    }
    if context_size_error(&lower) {
        return "context-size-refused".to_owned();
    }
    if request_body_size_rejection(status, &lower) {
        return "upstream-request-body-too-large".to_owned();
    }
    if crate::responses_bridge::is_responses_schema_unsupported(status, bytes) {
        return "responses-schema-unsupported".to_owned();
    }
    if status == 400 && lower.contains("audio input is not supported by this model") {
        return "audio-input-unsupported".to_owned();
    }
    if status == 400
        && (lower.contains("invalid_audio_data")
            || lower.contains("we couldn't read the audio input"))
    {
        return "invalid-audio-data".to_owned();
    }
    if matches!(status, 400 | 422)
        && (lower.contains("could not be processed by the model")
            || lower.contains(
                "the request could not be processed. please review your input and try again.",
            ))
    {
        return "upstream-request-unprocessable".to_owned();
    }
    if upstream_input_modality_unsupported(status, &lower) {
        return "upstream-input-modality-unsupported".to_owned();
    }
    if matches!(status, 400 | 422) && image_parameter_or_capability_bad_request(&lower) {
        return "image-parameter-or-capability-bad-request".to_owned();
    }
    if super::streaming_recovery::upstream_model_not_found(status, &lower) {
        return "upstream-model-not-found".to_owned();
    }
    if upstream_deployment_compatible_bad_request(status, bytes, &lower) {
        return "upstream-compatible-bad-request".to_owned();
    }
    if upstream_truncated_stream(&lower) {
        return "upstream-truncated-stream".to_owned();
    }
    if upstream_network_connectivity(&lower) {
        return "upstream-network-connectivity".to_owned();
    }
    if upstream_body_read_failed(&lower) {
        return "upstream-body-read-failed".to_owned();
    }
    if upstream_http_route_error(status, &lower) {
        return format!("upstream-status-{status}");
    }
    if upstream_temporary_text(&lower) {
        return "upstream-temporary-text".to_owned();
    }
    "other".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_modality_refusals_are_distinct_from_invalid_images_and_policy() {
        for message in [
            "本站只收文本，请去掉图片、音频、文件等非文本内容",
            "This endpoint only accepts text input",
            "Image input is not supported by this model",
        ] {
            for status in [400, 422] {
                assert_eq!(
                    trace_reason(status, message.as_bytes()),
                    "upstream-input-modality-unsupported",
                );
            }
        }
        assert_eq!(
            trace_reason(
                400,
                br#"{"error":{"message":"\u672c\u7ad9\u53ea\u6536\u6587\u672c"}}"#
            ),
            "upstream-input-modality-unsupported",
        );
        assert_eq!(
            trace_reason(
                400,
                b"content policy violation: only text input is supported"
            ),
            "terminal-prompt-or-policy",
        );
        for message in [
            "Invalid image data",
            "Unsupported image format",
            "Unsupported image size",
        ] {
            assert_ne!(
                trace_reason(400, message.as_bytes()),
                "upstream-input-modality-unsupported",
            );
        }
    }

    #[test]
    fn terminal_policy_precedes_account_and_image_branches() {
        assert_eq!(
            trace_reason(
                400,
                "生成的图片可能违反了关于与第三方内容相似性的防护限制，unsupported image size"
                    .as_bytes(),
            ),
            "terminal-prompt-or-policy"
        );
        assert_eq!(
            trace_reason(403, b"403 forbidden content policy violation"),
            "terminal-prompt-or-policy"
        );
    }

    #[test]
    fn route_owned_refusals_get_their_original_reasons() {
        assert_eq!(
            trace_reason(400, br#"{"type":"error","error":{"type":"invalid_request_error","message":"Upstream error: 400"}}"#),
            "upstream-channel-refused"
        );
        assert_eq!(
            trace_reason(
                400,
                br#"{"error":{"type":"invalid_request_error","message":"max_tokens is required"}}"#
            ),
            "other"
        );
        assert_eq!(
            trace_reason(
                503,
                br#"{"error":{"message":"No available accounts: this group only allows Claude Code clients"}}"#,
            ),
            "upstream-client-identity-required"
        );
        assert_eq!(
            trace_reason(503, br#"{"error":{"message":"No available accounts"}}"#),
            "upstream-relay-capacity"
        );
        assert_eq!(
            trace_reason(403, b"403 forbidden: upstream access forbidden"),
            "upstream-channel-refused"
        );
        assert_eq!(
            trace_reason(403, b"isQueued: true queueCount: 4 retryAfterSeconds: 30"),
            "upstream-queued"
        );
        assert_eq!(
            trace_reason(400, b"http 403 forbidden: invalid_api_key"),
            "upstream-session-rejected"
        );
        assert_eq!(
            trace_reason(400, b"account has been suspended"),
            "upstream-account-restricted"
        );
        assert_eq!(
            trace_reason(
                400,
                b"Claude Code 2.1.63 does not support this model; version 2.1.280 or newer is required",
            ),
            "upstream-client-version-rejected"
        );
        assert_eq!(
            trace_reason(400, b"Model x has not been priced by the administrator yet"),
            "upstream-model-unpriced"
        );
    }

    #[test]
    fn request_and_gateway_refusals_use_original_classifiers() {
        assert_eq!(
            trace_reason(
                400,
                b"invalid_request_error: tool_choice is not supported in thinking mode"
            ),
            "thinking-tool-choice-refused"
        );
        assert_eq!(
            trace_reason(400, b"invalid requested reasoning effort"),
            "reasoning-effort-unsupported"
        );
        assert_eq!(
            trace_reason(400, b"extra_body: extra inputs are not permitted"),
            "upstream-request-field-rejected"
        );
        assert_eq!(
            trace_reason(502, b"tools.defer_loading requires tools.tool_search"),
            "upstream-request-field-rejected"
        );
        assert_eq!(
            trace_reason(400, b"<html>400 Bad Request nginx OpenAIException"),
            "upstream-gateway-bad-request"
        );
        assert_eq!(
            trace_reason(413, b"request body storage capacity exhausted"),
            "upstream-request-body-capacity"
        );
        assert_eq!(
            trace_reason(400, b"no healthy deployment available"),
            "no-available-deployment"
        );
        assert_eq!(
            trace_reason(
                400,
                b"OpenAIException bad_response_status_code invalid_request_error"
            ),
            "upstream-compatible-bad-request"
        );
        assert_eq!(
            trace_reason(
                400,
                b"OpenAIException bad_response_status_code authentication failed"
            ),
            "other"
        );
    }

    #[test]
    fn generic_status_buckets_keep_404_generic_not_found_unclassified() {
        assert_eq!(trace_reason(404, b"404 page not found"), "other");
        assert_eq!(
            trace_reason(404, b"provider endpoint not found"),
            "upstream-status-404"
        );
        assert_eq!(trace_reason(429, b"rate limit"), "upstream-status-429");
        assert_eq!(
            trace_reason(400, b"rate limit, please retry later"),
            "upstream-temporary-text"
        );
        assert_eq!(
            trace_reason(
                502,
                b"peer closed connection without sending complete message body"
            ),
            "upstream-truncated-stream"
        );
        assert_eq!(
            trace_reason(502, b"error sending request: connection reset"),
            "upstream-network-connectivity"
        );
        assert_eq!(
            trace_reason(502, b"chunked encoding error while reading body"),
            "upstream-body-read-failed"
        );
    }

    #[test]
    fn minimax_input_shape_rejection_is_a_retryable_field_rejection() {
        let body = br#"{"error":{"message":"Invalid request: input is neither string nor array of items: Mismatch type string with value \"at index 2116007: mismatched type with value\\n\\n\\tlessly continue the work.\\n\"}]}]"}}"#;
        assert_eq!(trace_reason(400, body), "upstream-request-field-rejected");
    }
}
