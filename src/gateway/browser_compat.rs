//! Browser-compatible header retry for Cloudflare browser-signature blocks.
//!
//! Mirrors `_with_browser_compatible_headers` and
//! `_should_retry_with_browser_compatible_headers` in the original proxy:
//! allowlisted hosts get browser-shaped `Accept`, `Accept-Language` and
//! `User-Agent` before the request is sent, and a Cloudflare "error 1010"
//! refusal earns one retry with those headers forced.

use serde_json::Value;

pub(super) const ACCEPT: &str = "application/json, text/plain, */*";
pub(super) const ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";
pub(super) const RETRY_METADATA_KEY: &str = "_browser_compatible_headers_retry";

const BROWSER_COMPATIBLE_HEADER_HOSTS: [&str; 1] = ["headers.example"];

pub(super) fn api_base_host(api_base: &str) -> String {
    if api_base.is_empty() {
        return String::new();
    }
    let url = if api_base.contains("://") {
        api_base.to_owned()
    } else {
        format!("https://{api_base}")
    };
    reqwest::Url::parse(&url)
        .ok()
        .and_then(|value| value.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

pub(super) fn api_base_needs_browser_compatible_headers(api_base: &str) -> bool {
    let host = api_base_host(api_base);
    BROWSER_COMPATIBLE_HEADER_HOSTS
        .iter()
        .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")))
}

pub(super) fn request_forces_browser_compatible_headers(body: &Value) -> bool {
    if body.get(RETRY_METADATA_KEY) == Some(&Value::Bool(true)) {
        return true;
    }
    ["litellm_metadata", "metadata"].iter().any(|key| {
        body.get(*key)
            .and_then(Value::as_object)
            .and_then(|metadata| metadata.get(RETRY_METADATA_KEY))
            == Some(&Value::Bool(true))
    })
}

pub(super) fn is_browser_compatible_user_agent(value: &str) -> bool {
    value.to_ascii_lowercase().contains("mozilla/")
}

pub(super) fn is_replaceable_default_user_agent(value: &str) -> bool {
    let normalized = value.trim().to_ascii_lowercase();
    [
        "python-urllib/",
        "python-requests/",
        "curl/",
        "go-http-client/",
    ]
    .iter()
    .any(|prefix| normalized.starts_with(prefix))
}

pub(super) fn is_cloudflare_browser_signature_block_error(status: u16, text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    if status != 400 && status != 403 && !text.contains("error 1010") {
        return false;
    }
    [
        "cloudflare error 1010",
        "error 1010",
        "browser's signature",
        "browser signature",
        "site owner has blocked access",
        "access based on your browser",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

pub(super) fn should_retry_with_browser_compatible_headers(
    body: &Value,
    status: u16,
    text: &str,
) -> bool {
    !request_forces_browser_compatible_headers(body)
        && is_cloudflare_browser_signature_block_error(status, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn browser_compatible_hosts_match_exact_and_subdomain_only() {
        assert!(api_base_needs_browser_compatible_headers(
            "https://headers.example/v1"
        ));
        assert!(api_base_needs_browser_compatible_headers(
            "https://sub.headers.example/v1"
        ));
        assert!(api_base_needs_browser_compatible_headers("headers.example"));
        assert!(!api_base_needs_browser_compatible_headers(
            "https://evilheaders.example/v1"
        ));
        assert!(!api_base_needs_browser_compatible_headers(
            "https://headers.example.evil.com/v1"
        ));
        assert!(!api_base_needs_browser_compatible_headers(""));
        assert_eq!(
            api_base_host("https://Headers.Example:8443/x"),
            "headers.example"
        );
    }

    #[test]
    fn browser_compatible_retry_metadata_flag_accepts_all_original_containers() {
        assert!(request_forces_browser_compatible_headers(
            &json!({RETRY_METADATA_KEY: true})
        ));
        assert!(request_forces_browser_compatible_headers(
            &json!({"litellm_metadata": {RETRY_METADATA_KEY: true}})
        ));
        assert!(request_forces_browser_compatible_headers(
            &json!({"metadata": {RETRY_METADATA_KEY: true}})
        ));
        assert!(!request_forces_browser_compatible_headers(
            &json!({"litellm_metadata": {RETRY_METADATA_KEY: "true"}})
        ));
        assert!(!request_forces_browser_compatible_headers(&json!({})));
    }

    #[test]
    fn cloudflare_browser_signature_block_classification_matches_original() {
        let text = "Cloudflare Error 1010: Access denied. The site owner has blocked access based on your browser's signature.";
        assert!(is_cloudflare_browser_signature_block_error(403, text));
        assert!(is_cloudflare_browser_signature_block_error(400, text));
        assert!(is_cloudflare_browser_signature_block_error(500, text));
        assert!(!is_cloudflare_browser_signature_block_error(
            403,
            "upstream said no"
        ));
        assert!(is_cloudflare_browser_signature_block_error(
            502,
            "error 1010"
        ));
        // The original only gates on the status code when the text has no
        // "error 1010" marker at all; a marked body qualifies at any status.
        assert!(is_cloudflare_browser_signature_block_error(200, text));
    }

    #[test]
    fn browser_compatible_user_agent_helpers_match_original_allowlists() {
        assert!(is_browser_compatible_user_agent("Mozilla/5.0 (Macintosh)"));
        assert!(!is_browser_compatible_user_agent("codex-local/1.2.3"));
        assert!(is_replaceable_default_user_agent("Python-urllib/3.9"));
        assert!(is_replaceable_default_user_agent("python-requests/2.32"));
        assert!(is_replaceable_default_user_agent(" curl/8.7.1 "));
        assert!(is_replaceable_default_user_agent("Go-http-client/1.1"));
        assert!(!is_replaceable_default_user_agent("Mozilla/5.0"));
        assert!(!is_replaceable_default_user_agent("codex-local/1.2.3"));
    }

    #[test]
    fn forced_browser_headers_do_not_retry_again() {
        let forced = json!({"litellm_metadata": {RETRY_METADATA_KEY: true}});
        assert!(!should_retry_with_browser_compatible_headers(
            &forced,
            403,
            "cloudflare error 1010 browser's signature"
        ));
        assert!(should_retry_with_browser_compatible_headers(
            &json!({}),
            403,
            "cloudflare error 1010 browser's signature"
        ));
    }
}
