//! Codex Desktop Fast-default service tier handling.
//!
//! Codex can omit service_tier after it normalizes its own Fast setting.
//! Only an explicit native /v1/responses request carrying reliable Codex
//! evidence is eligible. An incoming service_tier key of any value, including
//! null, is always preserved.

use axum::http::{HeaderMap, Method};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const METADATA_KEY: &str = "codex_fast_default_service_tier";
const DEFAULT_TIER: &str = "priority";

fn nonempty_header(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn metadata_has_codex_evidence(object: &serde_json::Map<String, Value>) -> bool {
    object.iter().any(|(key, value)| {
        let key = key.to_ascii_lowercase();
        value.as_str().is_some_and(|value| !value.trim().is_empty())
            && (key.starts_with("x-codex-") || key == "x-openai-internal-codex-responses-lite")
    })
}

fn has_reliable_codex_evidence(headers: &HeaderMap, body: &Value) -> bool {
    for name in [
        "x-codex-turn-metadata",
        "x-codex-window-id",
        "x-codex-beta-features",
        "x-codex-installation-id",
        "x-openai-internal-codex-responses-lite",
    ] {
        if nonempty_header(headers, name) {
            return true;
        }
    }
    let originator = headers
        .get("originator")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let user_agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if originator.contains("codex") && user_agent.contains("codex") {
        return true;
    }

    fn container_has_evidence(value: &Value) -> bool {
        value.as_object().is_some_and(metadata_has_codex_evidence)
    }
    container_has_evidence(body)
        || [
            "litellm_params",
            "litellm_metadata",
            "metadata",
            "client_metadata",
        ]
        .iter()
        .any(|key| body.get(*key).is_some_and(container_has_evidence))
}

fn is_native_responses(method: &Method, path: &str) -> bool {
    method == Method::POST
        && path
            .trim_end_matches('/')
            .to_ascii_lowercase()
            .ends_with("/v1/responses")
}

fn explicitly_supplies_tier(body: &Value) -> bool {
    body.as_object().is_some_and(|object| {
        object.contains_key("service_tier")
            || object
                .get("extra_body")
                .and_then(Value::as_object)
                .is_some_and(|extra| extra.contains_key("service_tier"))
    })
}

fn already_injected(body: &Value) -> bool {
    body.get("litellm_metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get(METADATA_KEY))
        .and_then(Value::as_str)
        == Some(DEFAULT_TIER)
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return std::env::var_os("HOME").map(PathBuf::from).unwrap_or(path);
    }
    if let Some(rest) = text.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    path
}

fn configured_codex_path() -> PathBuf {
    let configured = std::env::var("CODEX_HOME").unwrap_or_default();
    let trimmed = configured.trim();
    let home = if trimmed.is_empty() {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(".codex")
    } else {
        expand_tilde(PathBuf::from(trimmed))
    };
    home.join("config.toml")
}

fn read_fast_config(path: &Path) -> (bool, Option<String>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (false, None);
    };
    let Ok(value) = toml::from_str::<toml::Value>(&text) else {
        return (false, None);
    };
    let tier = value
        .get("service_tier")
        .and_then(toml::Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let fast_mode = value
        .get("features")
        .and_then(toml::Value::as_table)
        .and_then(|features| features.get("fast_mode"))
        .and_then(toml::Value::as_bool)
        == Some(true);
    let enabled = fast_mode && matches!(tier.as_str(), "fast" | "priority");
    (enabled, (!tier.is_empty()).then_some(tier))
}

fn inject_with_config_path(
    headers: &HeaderMap,
    method: &Method,
    path: &str,
    body: &mut Value,
    config_path: &Path,
) -> bool {
    if !is_native_responses(method, path)
        || already_injected(body)
        || !has_reliable_codex_evidence(headers, body)
        || explicitly_supplies_tier(body)
    {
        return false;
    }
    let (enabled, _configured_tier) = read_fast_config(config_path);
    if !enabled {
        return false;
    }
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    object.insert("service_tier".into(), json!(DEFAULT_TIER));
    let metadata = object
        .entry("litellm_metadata")
        .or_insert_with(|| json!({}));
    if !metadata.is_object() {
        *metadata = json!({});
    }
    metadata
        .as_object_mut()
        .expect("metadata was normalized to an object")
        .insert(METADATA_KEY.into(), json!(DEFAULT_TIER));
    true
}

/// Inject the Codex Fast default for an eligible native Responses request.
/// Returns true only when this call changed the body.
pub(super) fn inject_default_service_tier(
    headers: &HeaderMap,
    method: &Method,
    path: &str,
    body: &mut Value,
) -> bool {
    inject_with_config_path(headers, method, path, body, &configured_codex_path())
}

/// Return the injected request tier when the request carries the internal
/// Codex Fast default marker.  This is the same guard the original trace path
/// uses before looking at any response data.
pub(super) fn injected_request_service_tier(body: &Value) -> Option<String> {
    already_injected(body)
        .then(|| request_service_tier(body).unwrap_or_else(|| DEFAULT_TIER.to_owned()))
}

pub(super) fn request_service_tier(body: &Value) -> Option<String> {
    body.get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Return the tier reported by a Responses payload, including a nested
/// `response` wrapper, exactly as the original helper does.
pub(super) fn response_service_tier(response: &Value) -> Option<String> {
    let nested = response.get("response").filter(|value| value.is_object());
    for candidate in std::iter::once(response).chain(nested) {
        if let Some(value) = candidate.get("service_tier").and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Recognize terminal Responses failure events without inspecting or exposing
/// the provider's arbitrary message text.
pub(super) fn response_indicates_failure(response: &Value) -> bool {
    let kind = response
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "response.failed" | "response.incomplete" | "error"
    ) {
        return true;
    }
    let nested = response
        .get("response")
        .filter(|value| value.is_object())
        .unwrap_or(response);
    nested
        .get("status")
        .and_then(Value::as_str)
        .map(|status| status.trim().to_ascii_lowercase())
        .is_some_and(|status| matches!(status.as_str(), "failed" | "incomplete" | "cancelled"))
}

/// Field set for `codex_fast_default_service_tier_result`.  The caller emits
/// the route trace (with request/deployment context) only when this is called
/// for a request that actually received the injected default.
pub(super) fn result_trace_fields(
    request_service_tier: Option<&str>,
    response: Option<&Value>,
    outcome: &str,
) -> Value {
    let injected_tier = DEFAULT_TIER;
    let upstream_tier = response.and_then(response_service_tier);
    let upstream_tier = upstream_tier.as_deref();
    let confirmed = upstream_tier.is_some();
    let priority_confirmed = upstream_tier == Some(injected_tier);
    json!({
        "outcome": outcome,
        "codex_fast_default_injected": true,
        "service_tier": injected_tier,
        "requested_service_tier": injected_tier,
        "upstream_service_tier": upstream_tier,
        "final_service_tier": upstream_tier,
        "final_request_service_tier": request_service_tier,
        "final_tier_confirmed": confirmed,
        "upstream_tier_reported": confirmed,
        "upstream_priority_confirmed": priority_confirmed,
        "upstream_tier_differs": upstream_tier.is_some_and(|tier| tier != injected_tier),
        "priority_rejected_or_unconfirmed": matches!(outcome, "failure" | "stream_failure")
            || !priority_confirmed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("Codex Desktop/1.0"));
        headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
        headers
    }

    fn config(text: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        file
    }

    #[test]
    fn enabled_fast_config_injects_priority_and_metadata() {
        let config = config(
            r#"service_tier = "fast"
[features]
fast_mode = true
"#,
        );
        let mut body = json!({"model":"default-chat","input":"hello"});
        assert!(inject_with_config_path(
            &headers(),
            &Method::POST,
            "/v1/responses",
            &mut body,
            config.path()
        ));
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["litellm_metadata"][METADATA_KEY], "priority");
    }

    #[test]
    fn explicit_service_tier_is_never_overwritten_even_when_null() {
        let config = config(
            r#"service_tier = "priority"
[features]
fast_mode = true
"#,
        );
        for tier in [
            json!("standard"),
            json!("priority"),
            json!(null),
            json!("flex"),
        ] {
            let mut body = json!({"model":"default-chat","input":"hello","service_tier":tier});
            assert!(!inject_with_config_path(
                &headers(),
                &Method::POST,
                "/v1/responses",
                &mut body,
                config.path()
            ));
            assert!(body.get("litellm_metadata").is_none());
        }
    }

    #[test]
    fn non_codex_and_non_native_requests_are_untouched() {
        let config = config(
            r#"service_tier = "fast"
[features]
fast_mode = true
"#,
        );
        let mut body = json!({"model":"default-chat","input":"hello"});
        let mut curl = HeaderMap::new();
        curl.insert("user-agent", HeaderValue::from_static("curl/8.0"));
        assert!(!inject_with_config_path(
            &curl,
            &Method::POST,
            "/v1/responses",
            &mut body,
            config.path()
        ));
        assert!(!inject_with_config_path(
            &headers(),
            &Method::GET,
            "/v1/responses",
            &mut body,
            config.path()
        ));
        assert!(!inject_with_config_path(
            &headers(),
            &Method::POST,
            "/v1/chat/completions",
            &mut body,
            config.path()
        ));
        assert!(body.get("service_tier").is_none());
    }

    #[test]
    fn malformed_or_disabled_config_is_fail_closed() {
        for text in [
            r#"service_tier = "fast"
[features]
fast_mode = false
"#,
            r#"service_tier = "standard"
[features]
fast_mode = true
"#,
            "not toml = [",
        ] {
            let config = config(text);
            let mut body = json!({"model":"default-chat","input":"hello"});
            assert!(!inject_with_config_path(
                &headers(),
                &Method::POST,
                "/v1/responses",
                &mut body,
                config.path()
            ));
            assert!(body.get("service_tier").is_none());
        }
    }

    #[test]
    fn reading_the_config_each_time_observes_atomic_replacement() {
        let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        std::fs::write(
            &path,
            r#"service_tier = "fast"
[features]
fast_mode = false
"#,
        )
        .unwrap();
        let mut first = json!({"model":"default-chat","input":"hello"});
        assert!(!inject_with_config_path(
            &headers(),
            &Method::POST,
            "/v1/responses",
            &mut first,
            &path
        ));
        std::fs::write(
            &path,
            r#"service_tier = "priority"
[features]
fast_mode = true
"#,
        )
        .unwrap();
        let mut second = json!({"model":"default-chat","input":"hello"});
        assert!(inject_with_config_path(
            &headers(),
            &Method::POST,
            "/v1/responses",
            &mut second,
            &path
        ));
    }

    #[test]
    fn response_service_tier_and_terminal_failure_match_the_original_shapes() {
        assert_eq!(
            response_service_tier(&json!({"service_tier": " Priority "})).as_deref(),
            Some("priority")
        );
        assert_eq!(
            response_service_tier(&json!({"response": {"service_tier": "STANDARD"}})).as_deref(),
            Some("standard")
        );
        assert_eq!(response_service_tier(&json!({"service_tier": "  "})), None);
        for event in [
            json!({"type": "response.failed"}),
            json!({"type": "RESPONSE.INCOMPLETE"}),
            json!({"type": "error"}),
            json!({"response": {"status": "failed"}}),
            json!({"status": "cancelled"}),
        ] {
            assert!(response_indicates_failure(&event), "{event}");
        }
        assert!(!response_indicates_failure(
            &json!({"type": "response.completed"})
        ));
    }

    #[test]
    fn result_fields_confirm_reported_priority_and_flag_rejections() {
        let confirmed = result_trace_fields(
            Some("priority"),
            Some(&json!({"response": {"service_tier": "priority"}})),
            "stream_completed",
        );
        assert_eq!(confirmed["outcome"], "stream_completed");
        assert_eq!(confirmed["upstream_service_tier"], "priority");
        assert_eq!(confirmed["upstream_priority_confirmed"], true);
        assert_eq!(confirmed["priority_rejected_or_unconfirmed"], false);

        let missing = result_trace_fields(Some("priority"), None, "failure");
        assert_eq!(missing["outcome"], "failure");
        assert_eq!(missing["upstream_tier_reported"], false);
        assert_eq!(missing["priority_rejected_or_unconfirmed"], true);

        let differing = result_trace_fields(
            Some("priority"),
            Some(&json!({"service_tier": "standard"})),
            "success",
        );
        assert_eq!(differing["upstream_tier_differs"], true);
        assert_eq!(differing["priority_rejected_or_unconfirmed"], true);
    }
}
