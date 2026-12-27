use crate::model_contexts::{REASONING_LEVELS, ReasoningCapability};
use crate::{Shared, config::Route};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const UNSPECIFIED_REASONING_EFFORTS: [&str; 2] = ["disabled", "persistent"];
const REASONING_COMPAT_TTL_ENV: &str = "YOUNG_ROUTER_REASONING_COMPAT_TTL_SECONDS";
const REASONING_COMPAT_DEFAULT_TTL_SECONDS: f64 = 1800.0;
const GOOGLE_THINKING_CONFIG_MODE: &str = "google_thinking_level";
const REASONING_STRIP_MODE: &str = "strip";
const GOOGLE_THINKING_LEVELS: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];
const RETRY_METADATA_KEY: &str = "young_router_reasoning_parameters_compat_retry";
const REASONING_CONFIGURATION_ERROR_MARKERS: [&str; 6] = [
    "thinking configuration",
    "thinking config",
    "thinking_config",
    "gemini thinking",
    "reasoning configuration",
    "reasoning config",
];
const REASONING_CONFIGURATION_REJECTION_MARKERS: [&str; 13] = [
    "does not have a known",
    "has no known",
    "no known",
    "unknown",
    "not support",
    "does not support",
    "unsupported",
    "not allowed",
    "invalid",
    "convert_request_failed",
    "不支持",
    "未知",
    "无效",
];
const REASONING_EFFORT_ERROR_MARKERS: [&str; 2] = [
    "invalid requested reasoning effort",
    "effort has invalid value",
];

fn canonical_reasoning_level(value: &Value) -> Option<&'static str> {
    let raw = value.as_str()?.trim().to_ascii_lowercase();
    let normalized = if raw == "off" { "none" } else { raw.as_str() };
    REASONING_LEVELS
        .iter()
        .copied()
        .find(|level| *level == normalized)
}

fn served_reasoning_levels(capability: &ReasoningCapability) -> Vec<String> {
    let Some(mapping) = capability.thinking_level_map.as_ref() else {
        return capability.levels.clone();
    };
    let levels: Vec<String> = capability
        .levels
        .iter()
        .filter(|level| !matches!(mapping.get(*level), Some(None)))
        .cloned()
        .collect();
    if levels.is_empty() {
        capability.levels.clone()
    } else {
        levels
    }
}

fn clamp_reasoning_level(requested: &str, supported: &[String]) -> Option<String> {
    if supported.iter().any(|level| level == requested) {
        return Some(requested.to_owned());
    }
    let requested_index = REASONING_LEVELS
        .iter()
        .position(|level| *level == requested)?;
    let selected = REASONING_LEVELS
        .iter()
        .enumerate()
        .filter(|(_, level)| supported.iter().any(|item| item == *level))
        .min_by_key(|(index, _)| (index.abs_diff(requested_index), std::cmp::Reverse(*index)))
        .map(|(index, _)| index)?;
    Some(REASONING_LEVELS[selected].to_owned())
}

fn mapped_reasoning_effort(value: &Value, capability: &ReasoningCapability) -> Value {
    let Some(requested) = canonical_reasoning_level(value) else {
        return value.clone();
    };
    let served = served_reasoning_levels(capability);
    let Some(selected) = clamp_reasoning_level(requested, &served) else {
        return value.clone();
    };
    if let Some(mapping) = capability.thinking_level_map.as_ref()
        && let Some(Some(mapped)) = mapping.get(&selected)
    {
        return Value::String(mapped.clone());
    }
    Value::String(selected)
}

fn map_value(value: &Value, capability: &ReasoningCapability, in_reasoning: bool) -> (Value, bool) {
    let Value::Object(object) = value else {
        if !in_reasoning {
            return (value.clone(), false);
        }
        let mapped = mapped_reasoning_effort(value, capability);
        let changed = mapped != *value;
        return (mapped, changed);
    };
    let mut updated = Map::new();
    let mut changed = false;
    for (key, item) in object {
        match key.as_str() {
            "reasoning_effort" => {
                let mapped = mapped_reasoning_effort(item, capability);
                changed |= mapped != *item;
                updated.insert(key.clone(), mapped);
            }
            "reasoning" if item.is_object() => {
                let (mapped, item_changed) = map_value(item, capability, true);
                changed |= item_changed;
                updated.insert(key.clone(), mapped);
            }
            "effort" if in_reasoning => {
                let mapped = mapped_reasoning_effort(item, capability);
                changed |= mapped != *item;
                updated.insert(key.clone(), mapped);
            }
            "output_config" if item.is_object() => {
                let (mapped, item_changed) = map_value(item, capability, true);
                changed |= item_changed;
                updated.insert(key.clone(), mapped);
            }
            "extra_body" | "litellm_params" if item.is_object() => {
                let (mapped, item_changed) = map_value(item, capability, false);
                changed |= item_changed;
                updated.insert(key.clone(), mapped);
            }
            _ => {
                updated.insert(key.clone(), item.clone());
            }
        }
    }
    (Value::Object(updated), changed)
}

/// Reconcile the requested reasoning tier with the selected deployment's
/// declared ladder, including its per-level thinking map.
pub(super) fn map_reasoning_fields(body: &mut Value, capability: &ReasoningCapability) -> bool {
    let (mapped, changed) = map_value(body, capability, false);
    if changed {
        *body = mapped;
    }
    changed
}

fn is_unspecified_reasoning_effort(value: &Value) -> bool {
    value.as_str().is_some_and(|effort| {
        let lowered = effort.trim().to_ascii_lowercase();
        UNSPECIFIED_REASONING_EFFORTS
            .iter()
            .any(|item| *item == lowered)
    })
}

fn without_unspecified_effort(
    value: &Value,
    in_reasoning: bool,
    dropped: &mut Vec<String>,
) -> (Value, bool) {
    let Value::Object(object) = value else {
        return (value.clone(), false);
    };
    let mut updated = Map::new();
    let mut changed = false;
    for (key, item) in object {
        if key == "reasoning_effort" || (in_reasoning && key == "effort") {
            if is_unspecified_reasoning_effort(item) {
                changed = true;
                if let Some(effort) = item.as_str() {
                    dropped.push(effort.to_owned());
                }
            } else {
                updated.insert(key.clone(), item.clone());
            }
            continue;
        }
        if (key == "reasoning" || key == "output_config") && item.is_object() {
            let (nested, nested_changed) = without_unspecified_effort(item, true, dropped);
            changed |= nested_changed;
            if nested_changed && nested.as_object().is_some_and(Map::is_empty) {
                continue;
            }
            updated.insert(key.clone(), nested);
            continue;
        }
        if (key == "extra_body" || key == "litellm_params") && item.is_object() {
            let (nested, nested_changed) = without_unspecified_effort(item, false, dropped);
            changed |= nested_changed;
            updated.insert(key.clone(), nested);
            continue;
        }
        updated.insert(key.clone(), item.clone());
    }
    (Value::Object(updated), changed)
}

/// Remove client effort spellings that name no tier (Codex persistent mode's
/// "disabled" and a literal "persistent"), preserving the rest of the
/// reasoning container.  Returns the spellings removed for the trace.
pub(super) fn normalize_unspecified_effort(body: &mut Value) -> Vec<String> {
    let mut dropped = Vec::new();
    let (normalized, changed) = without_unspecified_effort(body, false, &mut dropped);
    if changed {
        *body = normalized;
    }
    dropped
}

pub(super) fn request_reasoning_level(body: &Value) -> Option<&'static str> {
    if let Some(level) = canonical_reasoning_level(&body["reasoning_effort"]) {
        return Some(level);
    }
    if let Some(level) = body
        .get("reasoning")
        .and_then(|value| value.get("effort"))
        .and_then(canonical_reasoning_level)
    {
        return Some(level);
    }
    if let Some(level) = body
        .get("output_config")
        .and_then(|value| value.get("effort"))
        .and_then(canonical_reasoning_level)
    {
        return Some(level);
    }
    for container_key in ["extra_body", "litellm_params"] {
        let Some(container) = body.get(container_key) else {
            continue;
        };
        if let Some(level) = canonical_reasoning_level(&container["reasoning_effort"]) {
            return Some(level);
        }
        if let Some(level) = container
            .get("reasoning")
            .and_then(|value| value.get("effort"))
            .and_then(canonical_reasoning_level)
        {
            return Some(level);
        }
        if let Some(level) = container
            .get("output_config")
            .and_then(|value| value.get("effort"))
            .and_then(canonical_reasoning_level)
        {
            return Some(level);
        }
    }
    None
}

/// Remove every client reasoning parameter, keeping non-reasoning fields of
/// `output_config`, `extra_body` and `litellm_params` intact.
pub(super) fn without_reasoning_parameters(value: &Value) -> (Value, bool) {
    let Value::Object(object) = value else {
        return (value.clone(), false);
    };
    let mut updated = Map::new();
    let mut changed = false;
    for (key, item) in object {
        if key == "reasoning_effort" || key == "reasoning" {
            changed = true;
            continue;
        }
        if key == "output_config" {
            if let Some(config) = item.as_object() {
                if !config.contains_key("effort") {
                    updated.insert(key.clone(), item.clone());
                    continue;
                }
                changed = true;
                let mut remaining = config.clone();
                remaining.remove("effort");
                if !remaining.is_empty() {
                    updated.insert(key.clone(), Value::Object(remaining));
                }
                continue;
            }
        }
        if (key == "extra_body" || key == "litellm_params") && item.is_object() {
            let (stripped, stripped_changed) = without_reasoning_parameters(item);
            if stripped_changed {
                changed = true;
                updated.insert(key.clone(), stripped);
                continue;
            }
        }
        updated.insert(key.clone(), item.clone());
    }
    if changed {
        (Value::Object(updated), true)
    } else {
        (value.clone(), false)
    }
}

pub(super) fn request_has_reasoning_parameters(value: &Value) -> bool {
    without_reasoning_parameters(value).1
}

/// Translate the client's canonical reasoning level into the native Google
/// thinking shape while removing the rejected OpenAI reasoning fields.
pub(super) fn with_google_thinking_level(
    body: &Value,
    capability: Option<&ReasoningCapability>,
) -> Option<Value> {
    let level = request_reasoning_level(body)?;
    let supported: Vec<String> = match capability {
        Some(capability) => served_reasoning_levels(capability)
            .into_iter()
            .filter(|level| GOOGLE_THINKING_LEVELS.iter().any(|item| *item == level))
            .collect(),
        None => GOOGLE_THINKING_LEVELS[..4]
            .iter()
            .map(|level| (*level).to_owned())
            .collect(),
    };
    let thinking_level = clamp_reasoning_level(level, &supported)?;
    let (stripped, _) = without_reasoning_parameters(body);
    let Value::Object(mut updated) = stripped else {
        return None;
    };
    let mut extra_body = updated
        .get("extra_body")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut gateway_body = extra_body
        .get("extra_body")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut google = gateway_body
        .get("google")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut thinking_config = google
        .get("thinking_config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if thinking_config.contains_key("thinking_level")
        || thinking_config.contains_key("thinking_budget")
    {
        return None;
    }
    thinking_config.insert("thinking_level".into(), Value::String(thinking_level));
    google.insert("thinking_config".into(), Value::Object(thinking_config));
    gateway_body.insert("google".into(), Value::Object(google));
    extra_body.insert("extra_body".into(), Value::Object(gateway_body));
    updated.insert("extra_body".into(), Value::Object(extra_body));
    Some(Value::Object(updated))
}

fn contains_marker(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

pub(super) fn is_reasoning_configuration_unsupported(status: u16, lower: &str) -> bool {
    matches!(status, 400 | 422)
        && !lower.is_empty()
        && contains_marker(lower, &REASONING_CONFIGURATION_ERROR_MARKERS)
        && contains_marker(lower, &REASONING_CONFIGURATION_REJECTION_MARKERS)
}

pub(super) fn is_reasoning_effort_unsupported_text(lower: &str) -> bool {
    !lower.is_empty() && contains_marker(lower, &REASONING_EFFORT_ERROR_MARKERS)
}

pub(super) fn is_reasoning_parameters_unsupported(status: u16, text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    is_reasoning_configuration_unsupported(status, &lower)
        || is_reasoning_effort_unsupported_text(&lower)
}

pub(super) fn reasoning_parameters_compat_attempted(body: &Value) -> bool {
    ["litellm_metadata", "metadata"].iter().any(|key| {
        body.get(*key)
            .and_then(Value::as_object)
            .and_then(|metadata| metadata.get(RETRY_METADATA_KEY))
            == Some(&Value::Bool(true))
    })
}

fn mark_reasoning_parameters_compat_retry(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let mut metadata = object
        .get("litellm_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.insert(RETRY_METADATA_KEY.into(), Value::Bool(true));
    object.insert("litellm_metadata".into(), Value::Object(metadata));
}

pub(super) struct ReasoningCompatCandidate {
    pub mode: &'static str,
    pub body: Value,
}

/// Build the compatible replays for a reasoning-configuration refusal.
///
/// A Gemini-family route keeps the requested level through the native Google
/// thinking shape first; every route then gets the field-stripping replay.
pub(super) fn reasoning_parameters_compat_retry_candidates(
    status: u16,
    text: &str,
    request: &Value,
    gemini_model: bool,
    capability: Option<&ReasoningCapability>,
) -> Vec<ReasoningCompatCandidate> {
    if reasoning_parameters_compat_attempted(request)
        || !is_reasoning_parameters_unsupported(status, text)
    {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    if gemini_model && let Some(mut body) = with_google_thinking_level(request, capability) {
        mark_reasoning_parameters_compat_retry(&mut body);
        candidates.push(ReasoningCompatCandidate {
            mode: GOOGLE_THINKING_CONFIG_MODE,
            body,
        });
    }
    let (mut stripped, changed) = without_reasoning_parameters(request);
    if changed {
        mark_reasoning_parameters_compat_retry(&mut stripped);
        candidates.push(ReasoningCompatCandidate {
            mode: REASONING_STRIP_MODE,
            body: stripped,
        });
    }
    candidates
}

pub(super) struct AppliedReasoningCompat {
    pub mode: &'static str,
    pub body: Value,
}

/// Apply the compatible reasoning shape remembered for this deployment.
pub(super) fn with_model_reasoning_parameter_support(
    body: &Value,
    cached_mode: &str,
    capability: Option<&ReasoningCapability>,
) -> Option<AppliedReasoningCompat> {
    if !request_has_reasoning_parameters(body) {
        return None;
    }
    let mut mode = if cached_mode == GOOGLE_THINKING_CONFIG_MODE {
        GOOGLE_THINKING_CONFIG_MODE
    } else {
        REASONING_STRIP_MODE
    };
    let mut applied = if mode == GOOGLE_THINKING_CONFIG_MODE {
        with_google_thinking_level(body, capability)
    } else {
        None
    };
    if applied.is_none() {
        mode = REASONING_STRIP_MODE;
        let (stripped, changed) = without_reasoning_parameters(body);
        if !changed {
            return None;
        }
        applied = Some(stripped);
    }
    let applied = applied?;
    if applied == *body {
        return None;
    }
    Some(AppliedReasoningCompat {
        mode,
        body: applied,
    })
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn compat_ttl_seconds() -> f64 {
    let raw = std::env::var(REASONING_COMPAT_TTL_ENV).unwrap_or_default();
    let value = raw.trim();
    if value.is_empty() {
        return REASONING_COMPAT_DEFAULT_TTL_SECONDS;
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|parsed| parsed.is_finite())
        .map(|parsed| parsed.max(0.0))
        .unwrap_or(REASONING_COMPAT_DEFAULT_TTL_SECONDS)
}

fn compat_state_path(app: &Shared) -> PathBuf {
    crate::runtime_store::state::deployment_cooldown_path()
        .unwrap_or_else(|| app.runtime.join("deployment-cooldowns.json"))
}

fn compat_cache_key(route: &Route) -> Option<String> {
    let id = route.id.trim();
    (!id.is_empty()).then(|| format!("id:{id}"))
}

pub(super) struct CachedReasoningCompat {
    pub mode: String,
    pub expires_at: f64,
    pub remaining_seconds: f64,
}

pub(super) fn cached_reasoning_parameters_compat(
    app: &Shared,
    route: &Route,
) -> Option<CachedReasoningCompat> {
    if compat_ttl_seconds() <= 0.0 {
        return None;
    }
    let cache_key = compat_cache_key(route)?;
    let state = crate::runtime_store::state::reasoning_parameters_compat(
        &compat_state_path(app),
        &cache_key,
        now(),
    )
    .ok()
    .flatten()?;
    let mode = state.get("mode")?.as_str()?.to_owned();
    let expires_at = state.get("expires_at")?.as_f64()?;
    let remaining_seconds = ((expires_at - now()).max(0.0) * 1000.0).round() / 1000.0;
    Some(CachedReasoningCompat {
        mode,
        expires_at,
        remaining_seconds,
    })
}

pub(super) struct RecordedReasoningCompat {
    pub cache_key: String,
    pub ttl_seconds: f64,
    pub expires_at: f64,
}

pub(super) fn record_reasoning_parameters_compat(
    app: &Shared,
    route: &Route,
    mode: &str,
    upstream_model: &str,
) -> Option<RecordedReasoningCompat> {
    let cache_key = compat_cache_key(route)?;
    let ttl_seconds = compat_ttl_seconds();
    let observed_at = now();
    let expires_at = if ttl_seconds > 0.0 {
        observed_at + ttl_seconds
    } else {
        0.0
    };
    let state = json!({
        "status": "compat",
        "mode": mode,
        "deployment_id": route.id,
        "route_key": route.info.get("route_key").cloned().unwrap_or(Value::Null),
        "upstream_model": upstream_model.trim(),
        "detected_at": observed_at,
        "expires_at": expires_at,
    });
    let _ = crate::runtime_store::state::record_reasoning_parameters_compat(
        &compat_state_path(app),
        &cache_key,
        &state,
        observed_at,
    );
    Some(RecordedReasoningCompat {
        cache_key,
        ttl_seconds,
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn capability(levels: &[&str], mapping: &[(&str, Option<&str>)]) -> ReasoningCapability {
        ReasoningCapability {
            reasoning: Some(true),
            levels: levels.iter().map(|level| (*level).to_owned()).collect(),
            default: None,
            thinking_level_map: Some(
                mapping
                    .iter()
                    .map(|(level, mapped)| ((*level).to_owned(), mapped.map(str::to_owned)))
                    .collect::<BTreeMap<_, _>>(),
            ),
        }
    }

    fn glm_flash_capability() -> ReasoningCapability {
        capability(
            &["low", "high", "max"],
            &[
                ("none", None),
                ("minimal", None),
                ("low", Some("low")),
                ("medium", None),
                ("high", Some("max")),
                ("xhigh", None),
                ("max", Some("max")),
            ],
        )
    }

    #[test]
    fn unspecified_effort_spellings_are_removed_and_empty_containers_drop() {
        let mut body = json!({
            "model": "agent",
            "reasoning": {"effort": "disabled"},
            "extra_body": {"reasoning": {"effort": "persistent", "summary": "auto"}},
            "litellm_params": {"reasoning_effort": "DISABLED"},
        });
        let dropped = normalize_unspecified_effort(&mut body);
        assert_eq!(dropped, vec!["disabled", "persistent", "DISABLED"]);
        assert!(body.get("reasoning").is_none());
        assert_eq!(body["extra_body"]["reasoning"], json!({"summary": "auto"}));
        assert!(body["litellm_params"].get("reasoning_effort").is_none());

        let mut only_summary = json!({
            "reasoning": {"effort": "persistent", "summary": "auto"},
            "output_config": {"effort": "disabled", "other": 1},
        });
        let dropped = normalize_unspecified_effort(&mut only_summary);
        assert_eq!(dropped, vec!["persistent", "disabled"]);
        assert_eq!(only_summary["reasoning"], json!({"summary": "auto"}));
        assert_eq!(only_summary["output_config"], json!({"other": 1}));
    }

    #[test]
    fn reasoning_effort_is_clamped_like_pi_and_maps_provider_spellings() {
        let kimi = capability(
            &["none", "high"],
            &[
                ("none", Some("off")),
                ("minimal", None),
                ("low", None),
                ("medium", None),
                ("high", Some("high")),
                ("xhigh", None),
                ("max", None),
            ],
        );
        let mut request = json!({
            "reasoning": {"effort": "low"},
            "reasoning_effort": "xhigh",
        });
        assert!(map_reasoning_fields(&mut request, &kimi));
        assert_eq!(request["reasoning"]["effort"], "high");
        assert_eq!(request["reasoning_effort"], "high");

        let custom = capability(
            &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
            &[
                ("none", Some("disabled")),
                ("minimal", Some("tiny")),
                ("low", Some("small")),
                ("medium", Some("balanced")),
                ("high", Some("deep")),
                ("xhigh", Some("xdeep")),
                ("max", Some("maximum")),
            ],
        );
        let mut request = json!({
            "model": "agent",
            "reasoning": {"effort": "none"},
            "extra_body": {"reasoning": {"effort": "max"}},
        });
        assert!(map_reasoning_fields(&mut request, &custom));
        assert_eq!(request["reasoning"]["effort"], "disabled");
        assert_eq!(request["extra_body"]["reasoning"]["effort"], "maximum");
    }

    #[test]
    fn glm_flash_folds_every_thinking_tier_onto_max_and_keeps_off_at_low() {
        let glm = glm_flash_capability();
        let effort = |sent: &str| {
            let mut body = json!({"reasoning": {"effort": sent, "summary": "auto"}});
            map_reasoning_fields(&mut body, &glm);
            body["reasoning"]["effort"].as_str().unwrap().to_owned()
        };
        assert_eq!(effort("high"), "max");
        assert_eq!(effort("max"), "max");
        assert_eq!(effort("xhigh"), "max");
        assert_eq!(effort("medium"), "max");
        assert_eq!(effort("low"), "low");
        assert_eq!(effort("off"), "low");
        assert_eq!(effort("none"), "low");
    }

    #[test]
    fn messages_effort_uses_nearest_served_level_and_prefers_high_on_tie() {
        let through_high = capability(
            &["none", "minimal", "low", "medium", "high"],
            &[
                ("none", Some("none")),
                ("minimal", None),
                ("low", Some("low")),
                ("medium", None),
                ("high", Some("high")),
                ("xhigh", None),
                ("max", None),
            ],
        );
        let effort = |sent: &str| {
            let mut body = json!({"output_config": {"effort": sent}});
            map_reasoning_fields(&mut body, &through_high);
            body["output_config"]["effort"].as_str().unwrap().to_owned()
        };
        assert_eq!(effort("medium"), "high");
        assert_eq!(effort("minimal"), "low");
        assert_eq!(effort("xhigh"), "high");
        assert_eq!(effort("max"), "high");
        assert_eq!(effort("ultra"), "high");
        assert_eq!(effort("low"), "low");
        assert_eq!(effort("none"), "none");
    }

    #[test]
    fn unrecognized_effort_and_capability_less_bodies_stay_unchanged() {
        let glm = glm_flash_capability();
        let mut body = json!({"reasoning_effort": "vendor-custom-level"});
        assert!(!map_reasoning_fields(&mut body, &glm));
        assert_eq!(body, json!({"reasoning_effort": "vendor-custom-level"}));

        let through_high = capability(
            &["none", "high"],
            &[("none", Some("none")), ("high", Some("high"))],
        );
        let mut body = json!({"reasoning": {"effort": "xhigh"}});
        assert!(map_reasoning_fields(&mut body, &through_high));
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[test]
    fn reasoning_parameter_strip_matches_original_shapes() {
        let request = json!({
            "model": "x",
            "reasoning": {"effort": "high", "summary": "auto"},
            "reasoning_effort": "high",
            "output_config": {"effort": "high", "format": {"type": "json"}},
            "extra_body": {"reasoning_effort": "high", "keep": 1},
            "litellm_params": {"reasoning": {"effort": "low"}, "keep": 2},
        });
        assert!(request_has_reasoning_parameters(&request));
        let (stripped, changed) = without_reasoning_parameters(&request);
        assert!(changed);
        assert!(stripped.get("reasoning").is_none());
        assert!(stripped.get("reasoning_effort").is_none());
        assert_eq!(
            stripped["output_config"],
            json!({"format": {"type": "json"}})
        );
        assert_eq!(stripped["extra_body"], json!({"keep": 1}));
        assert_eq!(stripped["litellm_params"], json!({"keep": 2}));
        assert_eq!(request["reasoning"]["effort"], "high");

        let (unchanged, changed) =
            without_reasoning_parameters(&json!({"model": "x", "messages": []}));
        assert!(!changed);
        assert_eq!(unchanged, json!({"model": "x", "messages": []}));
        let (empty_config, changed) =
            without_reasoning_parameters(&json!({"output_config": {"effort": "high"}}));
        assert!(changed);
        assert_eq!(empty_config, json!({}));
        let (empty_extra, changed) =
            without_reasoning_parameters(&json!({"extra_body": {"reasoning_effort": "high"}}));
        assert!(changed);
        assert_eq!(empty_extra, json!({"extra_body": {}}));
    }

    #[test]
    fn google_thinking_level_mapping_keeps_the_client_level() {
        for (effort, level) in [
            ("none", "minimal"),
            ("minimal", "minimal"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "high"),
            ("max", "high"),
        ] {
            let translated = with_google_thinking_level(
                &json!({"model": "[次]gemini-3.8-flash", "reasoning_effort": effort}),
                None,
            )
            .unwrap_or_else(|| panic!("missing level for {effort}"));
            assert!(translated.get("reasoning_effort").is_none());
            assert_eq!(
                translated["extra_body"]["extra_body"]["google"]["thinking_config"]["thinking_level"],
                level
            );
        }
        assert!(
            with_google_thinking_level(
                &json!({
                    "model": "[次]gemini-3.8-flash",
                    "reasoning_effort": "high",
                    "extra_body": {
                        "extra_body": {
                            "google": {"thinking_config": {"thinking_budget": 512}}
                        }
                    }
                }),
                None
            )
            .is_none()
        );
        assert!(
            with_google_thinking_level(
                &json!({"model": "[次]gemini-3.8-flash", "reasoning_effort": "vendor-custom"}),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn reasoning_parameter_compat_classification_and_candidates_match_original() {
        let request = json!({
            "model": "[次]gemini-3.8-flash",
            "reasoning_effort": "high",
            "model_info": {"id": "baa28073"},
        });
        let rejection = "OpenAIException - model \"[次]gemini-3.8-flash\" does not have a \
                         known gemini thinking configuration";
        let candidates =
            reasoning_parameters_compat_retry_candidates(400, rejection, &request, true, None);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.mode)
                .collect::<Vec<_>>(),
            vec!["google_thinking_level", "strip"]
        );
        let google = &candidates[0].body;
        assert!(google.get("reasoning_effort").is_none());
        assert_eq!(
            google["extra_body"]["extra_body"]["google"]["thinking_config"]["thinking_level"],
            "high"
        );
        assert_eq!(google["litellm_metadata"][RETRY_METADATA_KEY], true);
        let strip = &candidates[1].body;
        assert!(strip.get("reasoning_effort").is_none());
        assert!(strip.get("extra_body").is_none());
        assert_eq!(strip["litellm_metadata"][RETRY_METADATA_KEY], true);
        assert_eq!(request["reasoning_effort"], "high");
        assert!(
            reasoning_parameters_compat_retry_candidates(400, rejection, google, true, None)
                .is_empty()
        );

        let plain = reasoning_parameters_compat_retry_candidates(
            400,
            "invalid_request_error: model plain-model does not have a known thinking configuration",
            &json!({"model": "plain-model", "reasoning_effort": "high"}),
            false,
            None,
        );
        assert_eq!(
            plain
                .iter()
                .map(|candidate| candidate.mode)
                .collect::<Vec<_>>(),
            vec!["strip"]
        );
        assert!(
            reasoning_parameters_compat_retry_candidates(
                400,
                rejection,
                &json!({"model": "[次]gemini-3.8-flash", "messages": []}),
                true,
                None,
            )
            .is_empty()
        );
        assert!(
            reasoning_parameters_compat_retry_candidates(
                400,
                "invalid_request_error: messages must not be empty",
                &request,
                true,
                None,
            )
            .is_empty()
        );
        assert!(!is_reasoning_configuration_unsupported(
            400,
            "invalid_request_error: model gemini-3.8-flash is not available"
        ));
        assert!(!is_reasoning_configuration_unsupported(
            502,
            "model does not have a known gemini thinking configuration"
        ));
        assert!(is_reasoning_effort_unsupported_text(
            "invalid requested reasoning effort: ***.effort has invalid value \"disabled\""
        ));
        assert!(is_reasoning_parameters_unsupported(
            502,
            "OpenAIException - invalid requested reasoning effort: ***.***.effort has invalid value \"disabled\""
        ));

        let effort = reasoning_parameters_compat_retry_candidates(
            502,
            "OpenAIException - invalid requested reasoning effort: ***.***.effort has invalid value \"disabled\"",
            &json!({
                "model": "gpt-6.3-astra",
                "reasoning": {"effort": "max", "summary": "detailed"},
                "model_info": {"id": "e84be291"},
            }),
            false,
            None,
        );
        assert_eq!(effort.len(), 1);
        assert_eq!(effort[0].mode, "strip");
        assert!(effort[0].body.get("reasoning").is_none());
    }

    #[test]
    fn learned_reasoning_parameter_shape_is_applied_without_mutating_the_caller() {
        let request = json!({
            "model": "public-gemini",
            "reasoning": {"effort": "high"},
            "reasoning_effort": "high",
            "extra_body": {"reasoning_effort": "high"},
        });
        let applied =
            with_model_reasoning_parameter_support(&request, "google_thinking_level", None)
                .unwrap();
        assert_eq!(applied.mode, "google_thinking_level");
        assert!(applied.body.get("reasoning").is_none());
        assert!(applied.body.get("reasoning_effort").is_none());
        assert!(applied.body["extra_body"].get("reasoning_effort").is_none());
        assert_eq!(
            applied.body["extra_body"]["extra_body"]["google"]["thinking_config"]["thinking_level"],
            "high"
        );
        assert_eq!(request["reasoning_effort"], "high");

        let strip_request = json!({"model": "public-plain", "reasoning_effort": "high"});
        let applied =
            with_model_reasoning_parameter_support(&strip_request, "strip", None).unwrap();
        assert_eq!(applied.mode, "strip");
        assert!(applied.body.get("reasoning_effort").is_none());
        assert!(applied.body.get("extra_body").is_none());
        assert!(
            with_model_reasoning_parameter_support(
                &json!({"model": "public-gemini"}),
                "google_thinking_level",
                None
            )
            .is_none()
        );
    }
}
