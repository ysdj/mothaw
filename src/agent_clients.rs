//! Product names used to tell coding and general-agent clients apart.
//!
//! The list is data so the Rust gateway and the original Python gateway share
//! the same registry shape. A trailing hyphen is a family prefix; every other
//! entry is a complete product word so short names such as ``alma`` do not
//! match inside prose.

use crate::Shared;
use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::Response,
};
use serde_json::Value;
use std::sync::LazyLock;

const AGENT_HEADER: &str = "x-young-router-client";

static PREFIXES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let document: Value = serde_json::from_str(include_str!("agent_clients.json"))
        .expect("agent_clients.json is valid JSON");
    let mut prefixes: Vec<String> = Vec::new();
    for group in [
        document.get("ua_prefixes"),
        document.get("extra_ua_prefixes"),
    ] {
        let rows = group
            .and_then(Value::as_array)
            .expect("agent_clients.json prefix list is an array");
        for row in rows {
            let prefix = row
                .as_str()
                .expect("agent_clients.json prefix is a string")
                .trim()
                .to_ascii_lowercase();
            assert!(!prefix.is_empty(), "agent_clients.json prefix is not empty");
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        }
    }
    prefixes
});

fn boundary(bytes: &[u8], index: usize) -> bool {
    index == bytes.len() || !bytes[index].is_ascii_alphanumeric()
}

/// Whether a User-Agent names an agent product from the registry.
pub(crate) fn matches_user_agent(agent: &str) -> bool {
    let agent = agent.trim().to_ascii_lowercase();
    if agent.is_empty() {
        return false;
    }
    let bytes = agent.as_bytes();
    PREFIXES.iter().any(|marker| {
        agent.match_indices(marker).any(|(start, matched)| {
            if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
                return false;
            }
            let end = start + matched.len();
            marker.ends_with('-') || boundary(bytes, end)
        })
    })
}

fn valid_credential_tag(tag: &str) -> bool {
    let tag = tag.to_ascii_lowercase();
    let bytes = tag.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'.' | b'-'))
}

fn credential_tag<'a>(token: &'a str, master_key: &str) -> Option<&'a str> {
    if master_key.is_empty() {
        return None;
    }
    let tag = token.trim().strip_prefix(master_key)?.strip_prefix('-')?;
    valid_credential_tag(tag).then_some(tag)
}

fn rewrite_tagged_credentials(headers: &mut HeaderMap, master_key: &str) -> bool {
    let mut tagged = false;
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if let Some(value) = authorization
        && let Some((scheme, token)) = value.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
        && credential_tag(token.trim(), master_key).is_some()
        && let Ok(rewritten) = HeaderValue::from_str(&format!("{scheme} {master_key}"))
    {
        headers.insert(header::AUTHORIZATION, rewritten);
        tagged = true;
    }
    let api_key = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if let Some(value) = api_key
        && credential_tag(value.trim(), master_key).is_some()
        && let Ok(rewritten) = HeaderValue::from_str(master_key)
    {
        headers.insert("x-api-key", rewritten);
        tagged = true;
    }
    tagged
}

fn model_list_path(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    matches!(path, "/v1/models" | "/models" | "/codex/models")
        || path.starts_with("/api/model_selector/")
}

/// Accept an agent-tagged gateway credential and identify agent list reads.
///
/// The tag contains the complete master key, so accepting it grants no
/// additional access. It lets a client that only sends a generic User-Agent
/// name itself in the credential. Like the original middleware, the proxy
/// authenticates the rewritten master key while the listing filter sees the
/// agent identity.
pub(crate) async fn middleware(
    State(app): State<Shared>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == "/ipc" || path.starts_with("/ipc/") || path == "/ui" || path.starts_with("/ui/") {
        return next.run(request).await;
    }
    let list = model_list_path(path);
    let master_key = app.current().key.clone();
    let tagged = rewrite_tagged_credentials(request.headers_mut(), &master_key);
    if list {
        let agent_ua = request
            .headers()
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(matches_user_agent);
        if (tagged || agent_ua) && !request.headers().contains_key(AGENT_HEADER) {
            request
                .headers_mut()
                .insert(AGENT_HEADER, HeaderValue::from_static("agent"));
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::{
        HeaderMap, HeaderValue, matches_user_agent, model_list_path, rewrite_tagged_credentials,
    };

    #[test]
    fn matches_registered_products_and_respects_word_boundaries() {
        for agent in [
            "Codex Desktop/0.142.3",
            "qodercli/1.1.0",
            "Bun/1.3.14",
            "alma/0.1",
            "github-copilot/1.2",
            "workbuddy-ai/2.1.0",
            "pi-agent/1.0",
            "zed/0.1",
        ] {
            if agent == "Bun/1.3.14" {
                assert!(!matches_user_agent(agent), "{agent}");
            } else {
                assert!(matches_user_agent(agent), "{agent}");
            }
        }
        for agent in ["curl/8.7.1", "almanac/1.0", "myzed/1.0", ""] {
            assert!(!matches_user_agent(agent), "{agent}");
        }
        assert!(matches_user_agent("prefix pi-coding 1.0"));
    }

    #[test]
    fn tagged_credentials_are_rewritten_without_accepting_invalid_suffixes() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer router-secret-Qoder"),
        );
        assert!(rewrite_tagged_credentials(&mut headers, "router-secret"));
        assert_eq!(headers["authorization"], "Bearer router-secret");

        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("router-secret-qoder"));
        assert!(rewrite_tagged_credentials(&mut headers, "router-secret"));
        assert_eq!(headers["x-api-key"], "router-secret");

        for (name, value) in [
            ("authorization", "Bearer  router-secret-Qoder  "),
            ("x-api-key", "  router-secret-qoder  "),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(name, HeaderValue::from_static(value));
            assert!(rewrite_tagged_credentials(&mut headers, "router-secret"));
            assert_eq!(
                headers[name],
                if name == "authorization" {
                    "Bearer router-secret"
                } else {
                    "router-secret"
                }
            );
        }

        for invalid in ["router-secret", "router-secret-", "router-secret-bad!"] {
            let mut headers = HeaderMap::new();
            headers.insert("x-api-key", HeaderValue::from_str(invalid).unwrap());
            assert!(
                !rewrite_tagged_credentials(&mut headers, "router-secret"),
                "{invalid}"
            );
            assert_eq!(headers["x-api-key"], invalid);
        }
    }

    #[test]
    fn only_model_list_paths_are_marked_for_agent_filtering() {
        for path in [
            "/v1/models",
            "/models/",
            "/codex/models",
            "/api/model_selector/cc",
        ] {
            assert!(model_list_path(path), "{path}");
        }
        for path in [
            "/v1/chat/completions",
            "/api/model_selector",
            "/models/extra",
        ] {
            assert!(!model_list_path(path), "{path}");
        }
    }
}
