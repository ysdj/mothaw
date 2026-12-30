use serde_json::{Map, Value, json};

pub(crate) const SUPPORTS_CODEX_PERSISTENT_MODE: &str = "supports_codex_persistent_mode";
pub(crate) const CODEX_PERSISTENT_TURN_BUDGET: &str = "codex_persistent_turn_budget";

const WEB_SEARCH_CAPABILITY_ALIASES: &[(&str, &str)] = &[
    (
        "supports_responses_web_search",
        "supports_responses_web_search",
    ),
    ("supports_web_search", "supports_web_search"),
    ("supports_web_search_tool", "supports_web_search"),
    ("has_web_search_tool", "supports_web_search"),
    ("has_web_search", "supports_web_search"),
    ("web_search", "supports_web_search"),
    (
        "supportsResponsesWebSearch",
        "supports_responses_web_search",
    ),
    ("supportsWebSearch", "supports_web_search"),
    ("supportsWebSearchTool", "supports_web_search"),
    ("hasWebSearchTool", "supports_web_search"),
    ("hasWebSearch", "supports_web_search"),
    ("webSearch", "supports_web_search"),
];
const RESPONSES_COMPACTION_CAPABILITY_ALIASES: &[(&str, &str)] = &[
    (
        "supports_responses_compaction",
        "supports_responses_compaction",
    ),
    ("supports_compaction", "supports_responses_compaction"),
];
const CAPABILITY_CONTAINERS: &[&str] = &[
    "capabilities",
    "supported_capabilities",
    "model_info",
    "metadata",
    "extra",
    "model_info_extra",
    "features",
    "tools",
];
const WEB_SEARCH_CAPABILITY_LISTS: &[&str] = &[
    "supported_tools",
    "supported_features",
    "supported_parameters",
    "available_tools",
    "features",
    "capabilities",
    "supported_capabilities",
    "tools",
];
const WEB_SEARCH_CAPABILITY_MARKERS: &[&str] = &[
    "web_search",
    "web_search_preview",
    "web_search_options",
    "server_tool_web_search",
    "openrouter_web_search",
    "openrouter.web_search",
];

fn explicit_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(value) => value.as_f64().map(|number| number != 0.0),
        Value::String(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "enabled" => Some(true),
            "0" | "false" | "no" | "off" | "disabled" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn normalize_marker(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace(['-', ':'], "_")
}

fn list_marker<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    if let Some(marker) = value.as_str() {
        return Some(marker);
    }
    let item = value.as_object()?;
    if let Some(marker) = item.get("type")
        && !marker.is_null()
    {
        return marker.as_str();
    }
    if key == "tools" {
        return None;
    }
    if let Some(marker) = item.get("name") {
        return marker.as_str();
    }
    item.get("id").and_then(Value::as_str)
}

fn visit_declared_capabilities(
    container: &Value,
    depth: usize,
    capabilities: &mut Map<String, Value>,
    marker_found: &mut bool,
) {
    let Some(object) = container.as_object() else {
        return;
    };
    if depth > 2 {
        return;
    }
    for aliases in [
        WEB_SEARCH_CAPABILITY_ALIASES,
        RESPONSES_COMPACTION_CAPABILITY_ALIASES,
    ] {
        for (source, target) in aliases {
            if let Some(parsed) = object.get(*source).and_then(explicit_bool) {
                capabilities
                    .entry((*target).to_owned())
                    .or_insert(Value::Bool(parsed));
            }
        }
    }
    for key in WEB_SEARCH_CAPABILITY_LISTS {
        let Some(values) = object.get(*key).and_then(Value::as_array) else {
            continue;
        };
        for value in values {
            if list_marker(value, key).is_some_and(|marker| {
                WEB_SEARCH_CAPABILITY_MARKERS.contains(&normalize_marker(marker).as_str())
            }) {
                *marker_found = true;
            }
        }
    }
    if depth >= 2 {
        return;
    }
    for key in CAPABILITY_CONTAINERS {
        if let Some(nested) = object.get(*key)
            && nested.is_object()
        {
            visit_declared_capabilities(nested, depth + 1, capabilities, marker_found);
        }
    }
}

/// Extract web-search and Responses-compaction declarations from one model.
///
/// Explicit canonical keys win over aliases and nested metadata copies. Marker
/// lists imply web-search support only when no explicit value was declared.
pub(crate) fn web_search_and_compaction(source: &Value) -> Map<String, Value> {
    let mut capabilities = Map::new();
    let mut marker_found = false;
    visit_declared_capabilities(source, 0, &mut capabilities, &mut marker_found);
    if marker_found && !capabilities.contains_key("supports_web_search") {
        capabilities.insert("supports_web_search".into(), Value::Bool(true));
    }
    capabilities
}

pub(crate) fn web_search_capability_extra(source: &Value) -> Value {
    Value::Object(web_search_and_compaction(source))
}

fn reasoning_levels(model: &Value) -> Option<&Vec<Value>> {
    model
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
}

fn persistent_preset(model: &Value) -> bool {
    reasoning_levels(model).is_some_and(|levels| {
        levels
            .iter()
            .any(|level| level.get("effort").and_then(Value::as_str) == Some("persistent"))
    })
}

fn persistent_turn_budget(model: &Value) -> Option<Value> {
    let mut budget = model.get(CODEX_PERSISTENT_TURN_BUDGET).cloned();
    if budget.as_ref().is_none_or(Value::is_null) {
        budget = model
            .get("model_messages")
            .and_then(|messages| messages.get("persistent_turn_budget"))
            .cloned();
    }
    let object = budget.as_ref()?.as_object()?;
    let instructions = object.get("instructions")?.as_str()?;
    let deadline = object.get("deadline_template")?.as_str()?;
    let seconds = object.get("budget_seconds")?.as_u64()?;
    if seconds == 0 || seconds > 0xFFFF_FFFF {
        return None;
    }
    let refresh = match object.get("refresh_interval_seconds") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let amount = value.as_u64()?;
            if amount > 0xFFFF_FFFF {
                return None;
            }
            Some(amount)
        }
    };
    let mut value = json!({
        "instructions": instructions,
        "deadline_template": deadline,
        "budget_seconds": seconds,
    });
    if let Some(refresh) = refresh.filter(|amount| *amount > 0) {
        value["refresh_interval_seconds"] = refresh.into();
    }
    Some(value)
}

/// Normalize one credential's persistent-mode declaration.
///
/// The account roster may infer an unsupported mode from a complete ordinary
/// reasoning ladder. A regular provider catalog leaves that case unknown.
pub(crate) fn codex_persistent_declaration(model: &Value, codex_roster: bool) -> Option<Value> {
    let supported = match model
        .get(SUPPORTS_CODEX_PERSISTENT_MODE)
        .and_then(Value::as_bool)
    {
        Some(value) => value,
        None => {
            if persistent_preset(model) {
                true
            } else if codex_roster
                && reasoning_levels(model).is_some_and(|levels| {
                    levels
                        .iter()
                        .all(|level| level.get("effort").and_then(Value::as_str).is_some())
                })
            {
                false
            } else {
                return None;
            }
        }
    };
    let mut declared = json!({SUPPORTS_CODEX_PERSISTENT_MODE: supported});
    if supported && let Some(budget) = persistent_turn_budget(model) {
        declared[CODEX_PERSISTENT_TURN_BUDGET] = budget;
    }
    Some(declared)
}

fn persistent_catalog_capabilities(model: &Value) -> Option<Value> {
    if let Some(declared) = codex_persistent_declaration(model, false) {
        return Some(declared);
    }
    for key in ["model_info", "capabilities"] {
        if let Some(nested) = model.get(key).filter(|value| value.is_object())
            && let Some(declared) = codex_persistent_declaration(nested, false)
        {
            return Some(declared);
        }
    }
    None
}

/// Capabilities published for one standard provider catalog record.
pub(crate) fn catalog_capabilities(item: &Value) -> Map<String, Value> {
    let mut capabilities = web_search_and_compaction(item);
    if let Some(mode) = crate::config::ModelMode::declared(item, &Value::Null) {
        capabilities.insert("mode".into(), mode.mode().into());
    }
    if let Some(Value::Object(persistent)) = persistent_catalog_capabilities(item) {
        for (key, value) in persistent {
            capabilities.insert(key, value);
        }
    }
    capabilities
}

/// Move capability declarations from a new route's top-level draft fields into
/// its canonical `model_info_extra` bucket.
pub(crate) fn normalize_new_model_capabilities(model: &mut Value) -> Result<(), &'static str> {
    let combined = web_search_and_compaction(model);
    let has_web_search = combined.contains_key("supports_web_search")
        || combined.contains_key("supports_responses_web_search");
    let has_compaction = combined.contains_key("supports_responses_compaction");
    let persistent = codex_persistent_declaration(model, false);

    if has_web_search || has_compaction {
        let object = model.as_object_mut().ok_or("invalid model")?;
        let mut extra = object
            .get("model_info_extra")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if has_web_search {
            for (key, _) in WEB_SEARCH_CAPABILITY_ALIASES {
                extra.remove(*key);
            }
            for (key, value) in &combined {
                if key == "supports_web_search" || key == "supports_responses_web_search" {
                    extra.insert(key.clone(), value.clone());
                }
            }
        }
        if has_compaction {
            for (key, _) in RESPONSES_COMPACTION_CAPABILITY_ALIASES {
                extra.remove(*key);
            }
            if let Some(value) = combined.get("supports_responses_compaction") {
                extra.insert("supports_responses_compaction".into(), value.clone());
            }
        }
        object.insert("model_info_extra".into(), Value::Object(extra));
    }

    if let Some(Value::Object(persistent)) = persistent {
        let object = model.as_object_mut().ok_or("invalid model")?;
        let mut extra = match object.get("model_info_extra") {
            None => Map::new(),
            Some(Value::Object(extra)) => extra.clone(),
            Some(_) => return Err("invalid model info"),
        };
        extra.remove(CODEX_PERSISTENT_TURN_BUDGET);
        for (key, value) in persistent {
            extra.insert(key, value);
        }
        object.insert("model_info_extra".into(), Value::Object(extra));
    }

    if let Some(object) = model.as_object_mut() {
        if has_web_search {
            for (key, _) in WEB_SEARCH_CAPABILITY_ALIASES {
                object.remove(*key);
            }
        }
        if has_compaction {
            for (key, _) in RESPONSES_COMPACTION_CAPABILITY_ALIASES {
                object.remove(*key);
            }
        }
        object.remove(SUPPORTS_CODEX_PERSISTENT_MODE);
        object.remove(CODEX_PERSISTENT_TURN_BUDGET);
    }
    Ok(())
}
