use crate::{Shared, config::Route};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

const ALL_BUDGET_KEYS: [&str; 3] = ["max_output_tokens", "max_completion_tokens", "max_tokens"];
const OPTIONAL_BUDGET_KEYS: [&str; 2] = ["max_output_tokens", "max_completion_tokens"];
const CONTEXT_SIZED_BUDGET: f64 = 65_536.0;
const TTL_ENV: &str = "YOUNG_ROUTER_REASONING_COMPAT_TTL_SECONDS";
const DEFAULT_TTL_SECONDS: f64 = 1800.0;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn ttl_seconds() -> f64 {
    std::env::var(TTL_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .map(|value| value.max(0.0))
        .unwrap_or(DEFAULT_TTL_SECONDS)
}

fn budget_number(value: &Value) -> Option<f64> {
    if value.is_boolean() {
        return None;
    }
    value.as_f64().filter(|value| value.is_finite())
}

fn budget_suffix(value: &Value, cap: f64, allow_equal: bool) -> bool {
    budget_number(value).is_some_and(|number| {
        if allow_equal {
            number >= cap
        } else {
            number > cap
        }
    })
}

/// The ceiling named by an upstream "max tokens too large" refusal.
pub(super) fn refusal_cap(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    if !(lower.contains("max_tokens") || lower.contains("max tokens")) {
        return None;
    }
    if ![
        "does not support max tokens >",
        "max_tokens is too large",
        "max tokens is too large",
        "supports at most",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return None;
    }
    let number = regex::Regex::new(r"(?i)max[ _]tokens\s*>\s*([0-9][0-9_,]*)")
        .ok()?
        .captures(text)
        .or_else(|| {
            regex::Regex::new(r"(?i)supports at most\s*([0-9][0-9_,]*)\s*(?:output\s*)?tokens")
                .ok()?
                .captures(text)
        })?
        .get(1)?
        .as_str()
        .replace(',', "")
        .replace('_', "");
    number.parse::<i64>().ok().filter(|value| *value > 0)
}

fn clamp_object(object: &mut serde_json::Map<String, Value>, cap: i64) -> bool {
    let mut changed = false;
    for key in ALL_BUDGET_KEYS {
        if object
            .get(key)
            .is_some_and(|value| budget_suffix(value, cap as f64, false))
        {
            object.insert(key.into(), json!(cap));
            changed = true;
        }
    }
    if let Some(extra) = object.get_mut("extra_body").and_then(Value::as_object_mut) {
        changed |= clamp_object(extra, cap);
    }
    changed
}

pub(super) fn clamp_budget(body: &mut Value, cap: i64) -> bool {
    body.as_object_mut()
        .is_some_and(|object| clamp_object(object, cap))
}

pub(super) fn exceeds_cap(body: &Value, cap: i64) -> bool {
    ALL_BUDGET_KEYS.iter().any(|key| {
        body.get(key)
            .is_some_and(|value| budget_suffix(value, cap as f64, false))
    }) || body
        .get("extra_body")
        .is_some_and(|extra| exceeds_cap(extra, cap))
}

fn strip_context_object(
    object: &mut serde_json::Map<String, Value>,
    learned_cap: Option<i64>,
) -> bool {
    let mut changed = false;
    for key in OPTIONAL_BUDGET_KEYS {
        let context_sized = object
            .get(key)
            .is_some_and(|value| budget_suffix(value, CONTEXT_SIZED_BUDGET, false));
        let exceeds_learned = learned_cap.is_some_and(|cap| {
            object
                .get(key)
                .is_some_and(|value| budget_suffix(value, cap as f64, false))
        });
        if context_sized || exceeds_learned {
            object.remove(key);
            changed = true;
        }
    }
    if let Some(extra) = object.get_mut("extra_body").and_then(Value::as_object_mut) {
        changed |= strip_context_object(extra, learned_cap);
    }
    changed
}

pub(super) fn strip_context_sized_budget(body: &mut Value, learned_cap: Option<i64>) -> bool {
    body.as_object_mut()
        .is_some_and(|object| strip_context_object(object, learned_cap))
}

pub(super) fn state_path(app: &Shared) -> std::path::PathBuf {
    crate::runtime_store::state::deployment_cooldown_path()
        .unwrap_or_else(|| app.runtime.join("deployment-cooldowns.json"))
}

fn state_key(route_id: &str) -> String {
    format!("id:{route_id}")
}

pub(super) fn learned_cap(app: &Shared, route: &Route) -> Option<i64> {
    if ttl_seconds() <= 0.0 {
        return None;
    }
    crate::runtime_store::state::output_token_cap(&state_path(app), &state_key(&route.id), now())
        .ok()
        .flatten()
}

pub(super) fn remember_cap(app: &Shared, route: &Route, cap: i64) {
    let ttl = ttl_seconds();
    let _ = crate::runtime_store::state::record_output_token_cap(
        &state_path(app),
        &state_key(&route.id),
        cap,
        Some(&route.id),
        route.info["route_key"].as_str(),
        now(),
        ttl,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refusal_text_names_the_ceiling_without_matching_unrelated_errors() {
        assert_eq!(
            refusal_cap(
                "invalid params, model[minimax-m4] does not support max tokens > 262,144 (2013)"
            ),
            Some(262_144)
        );
        assert_eq!(
            refusal_cap("max_tokens is too large: supports at most 4_096 output tokens"),
            Some(4_096)
        );
        assert_eq!(refusal_cap("messages must not be empty"), None);
        assert_eq!(refusal_cap("max_tokens is required"), None);
    }

    #[test]
    fn a_named_cap_clamps_required_budget_and_omits_optional_ones() {
        let mut body = json!({
            "max_tokens": 666749,
            "max_output_tokens": 666749,
            "max_completion_tokens": 666749,
            "extra_body": {"max_output_tokens": 666749},
            "max_context_tokens": 666749
        });
        assert!(exceeds_cap(&body, 262_144));
        assert!(strip_context_sized_budget(&mut body, Some(262_144)));
        assert!(clamp_budget(&mut body, 262_144));
        assert_eq!(body["max_tokens"], 262_144);
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body["extra_body"].get("max_output_tokens").is_none());
        assert_eq!(body["max_context_tokens"], 666749);
        assert!(!exceeds_cap(&body, 262_144));
    }

    #[test]
    fn context_sized_optional_budgets_are_removed_but_small_or_required_ones_stay() {
        let mut body = json!({
            "max_output_tokens": 666749,
            "max_completion_tokens": 666749,
            "max_tokens": 666749,
            "extra_body": {"max_output_tokens": 666749}
        });
        assert!(strip_context_sized_budget(&mut body, None));
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["max_tokens"], 666749);
        let mut small = json!({"max_output_tokens": 4096, "max_completion_tokens": 4096});
        assert!(!strip_context_sized_budget(&mut small, None));
        assert_eq!(small["max_output_tokens"], 4096);
    }

    #[test]
    fn learned_cap_also_prunes_optional_budgets_above_it() {
        let mut body = json!({"max_output_tokens": 5000, "max_completion_tokens": 4096});
        assert!(strip_context_sized_budget(&mut body, Some(4096)));
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["max_completion_tokens"], 4096);
    }
}
