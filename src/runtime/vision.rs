use super::{Failure, Values, schema::spec};
use serde_json::{Value, json};

pub(super) const CONFIG: &str = "YOUNG_ROUTER_DSH_VISION_ROUTER_CONFIG_JSON";
const QUICK: [(&str, &str); 7] = [
    ("YOUNG_ROUTER_DSH_VISION_ROUTER_ENABLED", "enabled"),
    ("YOUNG_ROUTER_DSH_VISION_ROUTER_BACKEND", "backend"),
    (
        "YOUNG_ROUTER_DSH_VISION_ROUTER_FREE_FALLBACK",
        "freeFallback",
    ),
    (
        "YOUNG_ROUTER_DSH_VISION_ROUTER_TIMEOUT_SECONDS",
        "timeoutSeconds",
    ),
    ("YOUNG_ROUTER_DSH_VISION_ROUTER_MAX_TOKENS", "maxTokens"),
    (
        "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_OLLAMA_ENABLED",
        "localOllama",
    ),
    (
        "YOUNG_ROUTER_DSH_VISION_ROUTER_LOCAL_LM_STUDIO_ENABLED",
        "localLmStudio",
    ),
];
pub(super) fn is_quick(key: &str) -> bool {
    QUICK.iter().any(|(k, _)| *k == key)
}

// Keep provider credentials and extra local provider fields inside the JSON document.
pub(super) fn project(
    values: &mut Values,
    updates: &Values,
    base: Option<&str>,
    clear: Option<&str>,
) -> Result<(), Failure> {
    let config = spec(CONFIG)?;
    let mut doc: Value = serde_json::from_str(&values[CONFIG]).unwrap();
    let defaults: Value = serde_json::from_str(&config.default).unwrap();
    let previous: Option<Value> = base.map(|s| serde_json::from_str(s).unwrap());
    for (key, field) in QUICK {
        let entry = spec(key)?;
        if clear == Some(key) {
            match field {
                "maxTokens" | "timeoutSeconds" => {
                    doc.as_object_mut().unwrap().remove(field);
                }
                "localOllama" | "localLmStudio" => set_local(&mut doc, field, false),
                _ => doc[field] = defaults[field].clone(),
            }
        } else if let Some(value) = updates.get(key) {
            if value == "inherit" || value.is_empty() {
                if let Some(prev) = &previous {
                    if let Some(v) = prev.get(field) {
                        doc[field] = v.clone()
                    } else {
                        doc.as_object_mut().unwrap().remove(field);
                    }
                }
            } else {
                match field {
                    "backend" => doc[field] = value.clone().into(),
                    "maxTokens" | "timeoutSeconds" => {
                        doc[field] = value.parse::<u64>().unwrap().into()
                    }
                    "localOllama" | "localLmStudio" => set_local(&mut doc, field, value == "on"),
                    _ => doc[field] = (value == "on").into(),
                }
            }
        }
        let effective = match field {
            "backend" => match doc[field].as_str() {
                Some(v @ ("auto" | "api" | "off" | "local")) => v.to_owned(),
                _ => "auto".into(),
            },
            "maxTokens" | "timeoutSeconds" => doc[field]
                .as_u64()
                .or_else(|| doc[field].as_str()?.parse().ok())
                .unwrap_or_else(|| defaults[field].as_u64().unwrap())
                .to_string(),
            "localOllama" | "localLmStudio" => if doc[field]["enabled"] == true {
                "on"
            } else {
                "off"
            }
            .into(),
            _ => if doc[field] == false { "off" } else { "on" }.into(),
        };
        values.insert(key, entry.normalize(&effective)?);
    }
    values.insert(CONFIG, config.normalize(&doc.to_string())?);
    Ok(())
}
fn set_local(doc: &mut Value, field: &str, enabled: bool) {
    if !doc[field].is_object() {
        doc[field] = json!({})
    }
    doc[field]["enabled"] = enabled.into();
}
