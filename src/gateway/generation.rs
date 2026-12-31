//! Runtime configuration and caller evidence for gateway-owned media tools.
//!
//! Wire-level exposure and follow-up construction live in
//! [`super::generation_requests`]. This module keeps only the pieces that need
//! the live application configuration or raw HTTP headers.

use crate::{Shared, config::Config};
use axum::http::HeaderMap;
use serde_json::Value;

const IMAGE: &str = "YOUNG_ROUTER_IMAGE_GENERATION_GUIDANCE_ENABLED";
const VIDEO: &str = "YOUNG_ROUTER_VIDEO_GENERATION_GUIDANCE_ENABLED";
const AUDIO: &str = "YOUNG_ROUTER_AUDIO_GENERATION_GUIDANCE_ENABLED";
const REALTIME: &str = "YOUNG_ROUTER_REALTIME_VOICE_GUIDANCE_ENABLED";

pub(super) fn enabled(app: &Shared, key: &str) -> bool {
    let value = std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| app.settings.get(key));
    value.is_none_or(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    })
}

/// Preserve the media tool order, then offer explicitly configured voice sessions.
pub(super) fn available_routes(
    app: &Shared,
    cfg: &Config,
) -> super::generation_requests::MediaRoutes {
    let mut metadata = crate::model_contexts::ListingMetadata::new(&cfg.doc, Some(&app.file));
    let mut routes = super::generation_requests::MediaRoutes::default();
    if enabled(app, IMAGE) {
        routes.image = metadata.image_generation_models();
    }
    if enabled(app, VIDEO) {
        routes.video = metadata.video_generation_models();
    }
    if enabled(app, AUDIO) {
        routes.audio = metadata.audio_generation_models();
    }
    let voice = enabled(app, REALTIME);
    for route in &cfg.routes {
        if route.realtime() {
            if voice
                && super::realtime::eligible(cfg, route)
                && !routes.realtime.contains(&route.name)
            {
                routes.realtime.push(route.name.clone());
            }
            continue;
        }
        match route.info.get("mode").and_then(Value::as_str) {
            Some("image_generation")
                if enabled(app, IMAGE) && !routes.image.contains(&route.name) =>
            {
                routes.image.push(route.name.clone())
            }
            Some("video_generation")
                if enabled(app, VIDEO) && !routes.video.contains(&route.name) =>
            {
                routes.video.push(route.name.clone())
            }
            Some("audio_generation")
                if enabled(app, AUDIO) && !routes.audio.contains(&route.name) =>
            {
                routes.audio.push(route.name.clone())
            }
            _ => {}
        }
    }
    routes
}

pub(super) fn codex_client(headers: &HeaderMap, body: &Value) -> bool {
    if body["input"].as_array().is_some_and(|items| {
        items
            .iter()
            .take_while(|item| item["type"] == "additional_tools")
            .any(|item| {
                item["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|tool| tool["type"] == "namespace" && tool["name"] == "functions")
                })
            })
    }) {
        return true;
    }
    if body["tools"].as_array().is_some_and(|tools| {
        let mut functions = false;
        let mut collaboration = false;
        for tool in tools {
            if tool["type"] == "namespace" {
                functions |= tool["name"] == "functions";
                collaboration |= tool["name"] == "collaboration";
            }
        }
        functions && collaboration
    }) {
        return true;
    }
    for name in [
        "x-codex-turn-metadata",
        "x-codex-window-id",
        "x-codex-beta-features",
        "x-codex-installation-id",
    ] {
        if headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| !value.trim().is_empty())
        {
            return true;
        }
    }
    for name in ["originator", "user-agent"] {
        if headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("codex"))
        {
            return true;
        }
    }
    for container in ["client_metadata", "litellm_metadata", "metadata"] {
        if body[container].as_object().is_some_and(|values| {
            values.iter().any(|(key, value)| {
                key.to_ascii_lowercase().starts_with("x-codex-")
                    && value.as_str().is_some_and(|value| !value.trim().is_empty())
            })
        }) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_evidence_is_narrow() {
        let mut headers = HeaderMap::new();
        assert!(!codex_client(&headers, &Value::Null));
        headers.insert("originator", "Codex Desktop".parse().unwrap());
        assert!(codex_client(&headers, &Value::Null));
        headers.clear();
        headers.insert("user-agent", "claude-cli/2.0".parse().unwrap());
        assert!(!codex_client(&headers, &Value::Null));
        let body = serde_json::json!({
            "metadata":{"x-codex-window-id":"thread:1"}
        });
        assert!(codex_client(&headers, &body));
        let body = serde_json::json!({
            "input":[
                {"type":"additional_tools","tools":[{"type":"namespace","name":"other"}]},
                {"type":"additional_tools","tools":[{"type":"namespace","name":"functions"}]}
            ]
        });
        assert!(codex_client(&HeaderMap::new(), &body));
        let body = serde_json::json!({
            "tools":[
                {"type":"namespace","name":"functions"},
                {"type":"namespace","name":"collaboration"}
            ]
        });
        assert!(codex_client(&HeaderMap::new(), &body));
    }
}
