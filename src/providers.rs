use crate::config::text;
use crate::model_capabilities::{SUPPORTS_CODEX_PERSISTENT_MODE, normalize_new_model_capabilities};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug)]
pub(crate) struct ProviderKeyRecord {
    pub id: String,
    pub name: String,
    pub value: String,
    pub source: Value,
}

pub(crate) fn scalar_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        value => value.to_string(),
    }
}

pub(crate) fn unbound_model(info: &Value) -> bool {
    scalar_string(&info["x-young-router-key-binding"]).trim() == "unbound"
}

pub(crate) fn stable_provider_key_id(provider: &str, name: &str) -> String {
    let digest = Sha256::digest(
        format!(
            "young-router-provider-key-v1\x1f{}\x1f{}",
            provider.trim(),
            name.trim()
        )
        .as_bytes(),
    );
    format!("provider-slot-{}", &format!("{digest:x}")[..32])
}

fn relay_source(value: &Value) -> Value {
    if text(&value["kind"]) != "relay" {
        return json!({"kind":"independent"});
    }
    let station = scalar_string(&value["station_id"]);
    let account = scalar_string(&value["account_id"]);
    let resource = scalar_string(&value["resource_id"]);
    if station.is_empty() || account.is_empty() || resource.is_empty() {
        return json!({"kind":"independent"});
    }
    json!({
        "kind":"relay",
        "station_id":station,
        "account_id":account,
        "resource_id":resource
    })
}

pub(crate) fn provider_key_records(
    provider_name: &str,
    provider: &Value,
) -> Vec<ProviderKeyRecord> {
    let slots = provider["x-young-router-relay-keys"]["slots"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let entries = provider["api_keys"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut records: Vec<ProviderKeyRecord> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let name = {
            let raw = scalar_string(&entry["name"]);
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                format!("key-{}", index + 1)
            } else {
                trimmed.to_owned()
            }
        };
        if records.iter().any(|record| record.name == name) {
            continue;
        }
        let slot = slots
            .iter()
            .find(|slot| scalar_string(&slot["api_key_name"]).trim() == name);
        let id = slot
            .map(|slot| scalar_string(&slot["id"]).trim().to_owned())
            .filter(|id| !id.is_empty())
            .or_else(|| {
                let id = scalar_string(&entry["id"]).trim().to_owned();
                (!id.is_empty()).then_some(id)
            })
            .unwrap_or_else(|| stable_provider_key_id(provider_name, &name));
        let source = slot
            .map(|slot| relay_source(&slot["source"]))
            .or_else(|| entry.get("source").map(relay_source))
            .unwrap_or_else(|| json!({"kind":"independent"}));
        records.push(ProviderKeyRecord {
            id,
            name,
            value: scalar_string(&entry["value"]),
            source,
        });
    }
    for slot in slots {
        let name = scalar_string(&slot["api_key_name"]).trim().to_owned();
        if name.is_empty() || records.iter().any(|record| record.name == name) {
            continue;
        }
        let id = {
            let raw = scalar_string(&slot["id"]);
            let raw = raw.trim();
            if raw.is_empty() {
                stable_provider_key_id(provider_name, &name)
            } else {
                raw.to_owned()
            }
        };
        records.push(ProviderKeyRecord {
            id,
            name,
            value: String::new(),
            source: relay_source(&slot["source"]),
        });
    }
    records
}

pub(crate) fn unmaterialized_relay_sources(doc: &Value) -> Vec<Value> {
    let mut sources = Vec::new();
    for provider in doc["providers"]
        .as_object()
        .into_iter()
        .flat_map(|p| p.values())
    {
        let slots = provider["x-young-router-relay-keys"]["slots"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let entries = provider["api_keys"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for slot in slots {
            if text(&slot["source"]["kind"]) != "relay" {
                continue;
            }
            let name = scalar_string(&slot["api_key_name"]);
            let name = name.trim();
            let id = scalar_string(&slot["id"]);
            let id = id.trim();
            let value = entries
                .iter()
                .find(|entry| {
                    scalar_string(&entry["name"]).trim() == name
                        || (!id.is_empty() && scalar_string(&entry["id"]).trim() == id)
                })
                .map(|entry| scalar_string(&entry["value"]))
                .unwrap_or_default();
            if value.trim().is_empty() {
                let source = relay_source(&slot["source"]);
                if !sources.iter().any(|existing| existing == &source) {
                    sources.push(source);
                }
            }
        }
    }
    sources
}

pub(crate) fn materialize_relay_bindings(
    doc: &mut Value,
    credentials: &std::collections::HashMap<(String, String), String>,
    require_all: bool,
) -> Result<usize, &'static str> {
    let Some(providers_value) = doc.get_mut("providers") else {
        return Ok(0);
    };
    if providers_value.is_null() {
        return Ok(0);
    }
    let providers = providers_value
        .as_object_mut()
        .ok_or("relay_binding_failed")?;
    let mut materialized = 0usize;
    for (provider_name, provider) in providers {
        let raw_slots = provider["x-young-router-relay-keys"]["slots"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if raw_slots
            .iter()
            .all(|slot| text(&slot["source"]["kind"]) != "relay")
        {
            continue;
        }
        let mut keys_value = provider["api_keys"].clone();
        if keys_value.is_null() {
            keys_value = json!([]);
        }
        if !keys_value.is_array() {
            return Err("relay_binding_failed");
        }
        let mut slots_value = provider["x-young-router-relay-keys"]["slots"].clone();
        if !slots_value.is_array() {
            return Err("relay_binding_failed");
        }
        let keys = keys_value.as_array_mut().ok_or("relay_binding_failed")?;
        let slots = slots_value.as_array_mut().ok_or("relay_binding_failed")?;
        let mut provider_materialized = 0usize;
        for slot in slots.iter_mut() {
            if text(&slot["source"]["kind"]) != "relay" {
                continue;
            }
            let source = relay_source(&slot["source"]);
            if source["kind"] != "relay" {
                return Err("relay_binding_failed");
            }
            let account_id = text(&source["account_id"]).trim().to_owned();
            let resource_id = text(&source["resource_id"]).trim().to_owned();
            let name = scalar_string(&slot["api_key_name"]);
            let name = name.trim();
            if name.is_empty() || account_id.is_empty() || resource_id.is_empty() {
                return Err("relay_binding_failed");
            }
            let current_value = keys
                .iter()
                .find(|entry| {
                    scalar_string(&entry["name"]).trim() == name
                        || (!scalar_string(&slot["id"]).trim().is_empty()
                            && scalar_string(&entry["id"]).trim()
                                == scalar_string(&slot["id"]).trim())
                })
                .map(|entry| scalar_string(&entry["value"]))
                .unwrap_or_default();
            let current = current_value.trim();
            let resolved = credentials
                .get(&(account_id.clone(), resource_id.clone()))
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .unwrap_or(current);
            if resolved.is_empty() {
                if require_all {
                    return Err("relay_binding_failed");
                }
                continue;
            }
            let mut slot_id = scalar_string(&slot["id"]);
            slot_id = slot_id.trim().to_owned();
            if slot_id.is_empty() {
                slot_id = stable_provider_key_id(provider_name, name);
                slot["id"] = slot_id.clone().into();
            }
            let entry_index = keys.iter().position(|entry| {
                scalar_string(&entry["name"]).trim() == name
                    || scalar_string(&entry["id"]).trim() == slot_id
            });
            let index = match entry_index {
                Some(index) => index,
                None => {
                    keys.push(json!({
                        "id":slot_id,
                        "name":name,
                        "value":"",
                    }));
                    keys.len() - 1
                }
            };
            if scalar_string(&keys[index]["name"]).trim().is_empty() {
                keys[index]["name"] = name.into();
            }
            if scalar_string(&keys[index]["id"]).trim().is_empty() {
                keys[index]["id"] = slot_id.into();
            }
            if resolved.len() > 16384 || resolved.contains(['\0', '\r', '\n']) {
                return Err("relay_binding_failed");
            }
            keys[index]["value"] = resolved.into();
            keys[index]["source"] = source;
            materialized += 1;
            provider_materialized += 1;
        }
        if provider_materialized == 0 {
            continue;
        }
        provider["api_keys"] = keys_value;
        provider["x-young-router-relay-keys"]["version"] = 1.into();
        provider["x-young-router-relay-keys"]["slots"] = slots_value;
        sync_primary_provider_key(provider);
    }
    Ok(materialized)
}

fn bool_value(value: &Value, default: bool) -> bool {
    match value {
        Value::Null => default,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        value => match scalar_string(value).trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "enabled" => true,
            "0" | "false" | "no" | "off" | "disabled" => false,
            _ => default,
        },
    }
}

pub(crate) fn positive_int(value: &Value) -> Option<u64> {
    match value {
        Value::Null | Value::Bool(_) => None,
        Value::Number(number) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_i64()
                    .filter(|number| *number > 0)
                    .map(|number| number as u64)
            })
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|number| number.is_finite() && number.fract() == 0.0 && *number > 0.0)
                    .map(|number| number as u64)
            }),
        value => {
            let raw = scalar_string(value);
            let raw = raw.trim().replace(',', "");
            (!raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| raw.parse::<u64>().ok())
                .flatten()
                .filter(|number| *number > 0)
        }
    }
}

pub(crate) fn order_value(value: &Value) -> Option<Value> {
    match value {
        Value::Null | Value::Bool(_) => None,
        Value::Number(number) => {
            let value = number.as_f64()?;
            if !value.is_finite() {
                return None;
            }
            if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
                Some((value as i64).into())
            } else {
                Some(value.into())
            }
        }
        value => {
            let raw = scalar_string(value);
            let raw = raw.trim();
            if raw.is_empty() {
                return None;
            }
            let value = raw.parse::<f64>().ok().filter(|value| value.is_finite())?;
            if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
                Some((value as i64).into())
            } else {
                Some(value.into())
            }
        }
    }
}

pub(crate) fn route_concurrency(value: &Value) -> Value {
    if matches!(value, Value::Null | Value::Bool(_)) {
        return Value::Null;
    }
    if value.is_string() && scalar_string(value).trim().is_empty() {
        return Value::Null;
    }
    let Some(value) = order_value(value) else {
        return Value::Null;
    };
    let number = value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.is_finite() && number.fract() == 0.0 && *number >= 0.0)
            .map(|number| number as u64)
    });
    number
        .filter(|number| *number <= 4096)
        .map(Value::from)
        .unwrap_or(Value::Null)
}

fn upstream_tokens(model: &str) -> Vec<String> {
    let lower = model.trim().to_ascii_lowercase();
    let model = lower
        .strip_prefix("openai/")
        .or_else(|| lower.strip_prefix("anthropic/"))
        .unwrap_or(&lower);
    model
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn inferred_surface(model: &str) -> &'static str {
    let tokens = upstream_tokens(model);
    if tokens
        .iter()
        .any(|token| matches!(token.as_str(), "claude" | "anthropic"))
    {
        return "anthropic";
    }
    let image = tokens
        .iter()
        .any(|token| matches!(token.as_str(), "image" | "imagen" | "dall" | "dalle"));
    if tokens.first().is_some_and(|token| token == "gpt") && !image {
        return "openai/responses";
    }
    "openai/chat"
}

pub(crate) fn base_api_surface(value: &str) -> Option<&'static str> {
    let value = value.trim();
    if value.is_empty() || value.starts_with("os.environ/") {
        return None;
    }
    let candidate = if value.contains("://") {
        value.to_owned()
    } else {
        format!("https://{value}")
    };
    let parsed = reqwest::Url::parse(&candidate).ok()?;
    let parts: Vec<String> = parsed
        .path_segments()?
        .filter(|part| !part.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let last = parts.last().map(String::as_str);
    if last == Some("messages")
        || last == Some("anthropic")
        || parts.len() >= 2
            && parts[parts.len() - 2] == "anthropic"
            && matches!(last, Some("v1" | "models"))
        || parts.len() >= 3
            && parts[parts.len() - 3..]
                .iter()
                .map(String::as_str)
                .eq(["anthropic", "v1", "models"])
    {
        return Some("anthropic");
    }
    (last == Some("responses")).then_some("openai/responses")
}

fn canonical_model(value: &str, surface: &str, auth_kind: &str) -> String {
    let mut name = value.trim();
    if name.is_empty() {
        return String::new();
    }
    if let Some((prefix, rest)) = name.split_once('/') {
        if matches!(prefix, "openai" | "anthropic" | "chatgpt") {
            name = rest.trim();
        } else if crate::config::is_upstream_model_prefix(prefix) {
            return name.to_owned();
        }
    }
    if name.is_empty() {
        return String::new();
    }
    let prefix = if auth_kind == "openai_login" {
        "chatgpt"
    } else if surface == "anthropic" {
        "anthropic"
    } else {
        "openai"
    };
    format!("{prefix}/{name}")
}

fn normalize_new_model(row: &mut Value, patch: &Value, provider: &Value) -> Result<()> {
    if let Some(base) = patch.get("api_base") {
        row["litellm_params"]["api_base"] = base.clone();
    }
    let model_name = text(&row["model_name"]).to_owned();
    if text(&row["litellm_params"]["model"]).is_empty() {
        row["litellm_params"]["model"] = model_name.into();
    }
    let raw_model = text(&row["litellm_params"]["model"]).to_owned();
    let route_base = text(&row["litellm_params"]["api_base"]);
    let base_surface =
        base_api_surface(route_base).or_else(|| base_api_surface(text(&provider["api_base"])));
    let explicit_surface = text(&row["model_info"]["upstream_url_surface"]);
    let codex_persistent = row["model_info"][SUPPORTS_CODEX_PERSISTENT_MODE] == true;
    let surface = if explicit_surface.is_empty() {
        base_surface.map(str::to_owned).unwrap_or_else(|| {
            if codex_persistent {
                "openai/responses".to_owned()
            } else {
                inferred_surface(&raw_model).to_owned()
            }
        })
    } else {
        explicit_surface.to_owned()
    };
    row["model_info"]["upstream_url_surface"] = surface.clone().into();
    if text(&row["model_info"]["upstream_protocol_mode"]).is_empty() {
        let mode = if surface == "anthropic"
            || surface == "openai/responses"
                && (codex_persistent || inferred_surface(&raw_model) == "openai/responses")
        {
            "fixed"
        } else {
            "fallback"
        };
        row["model_info"]["upstream_protocol_mode"] = mode.into();
    }
    let auth_kind = provider["x-young-router-provider-auth"]["kind"]
        .as_str()
        .unwrap_or("api_key");
    row["litellm_params"]["model"] = canonical_model(&raw_model, &surface, auth_kind).into();
    Ok(())
}

/// Apply the transport and credential defaults an account-backed provider owns
/// to one newly added route.  A route whose user already chose a protocol keeps
/// that choice; every new managed route starts pinned to its account's wire.
fn apply_account_route_defaults(provider_name: &str, provider: &Value, item: &mut Value) {
    if !item.is_object() {
        return;
    }
    let auth_kind = provider["x-young-router-provider-auth"]["kind"]
        .as_str()
        .unwrap_or("api_key");
    let (surface, mode, select_key) = match auth_kind {
        "openai_login" => ("openai/responses", "fixed", false),
        "workbuddy_login" | "workbuddy_global_login" => ("openai/chat", "fixed", true),
        "our_free_model_login" | "our_free_model_kilo" => ("", "fallback", true),
        _ => ("", "", false),
    };
    if !surface.is_empty()
        && scalar_string(&item["upstream_url_surface"])
            .trim()
            .is_empty()
    {
        item["upstream_url_surface"] = json!(surface);
    }
    if !mode.is_empty()
        && scalar_string(&item["upstream_protocol_mode"])
            .trim()
            .is_empty()
    {
        item["upstream_protocol_mode"] = json!(mode);
    }
    if select_key && let Some(key) = provider_key_records(provider_name, provider).first() {
        item["api_key_name"] = json!(key.name);
        item["provider_key_id"] = json!(key.id);
    }
}

fn route_protocol(info: &Value, upstream: &str) -> (&'static str, &'static str) {
    let raw_surface = text(&info["upstream_url_surface"]);
    let surface = match raw_surface {
        "openai/responses" | "openai/chat" | "anthropic" => match raw_surface {
            "openai/responses" => "openai/responses",
            "openai/chat" => "openai/chat",
            _ => "anthropic",
        },
        _ => inferred_surface(upstream),
    };
    let raw_mode = scalar_string(&info["upstream_protocol_mode"])
        .trim()
        .to_ascii_lowercase();
    let mode = match raw_mode.as_str() {
        "fixed" => "fixed",
        "fallback" => "fallback",
        _ if surface == "anthropic" => "fixed",
        _ if surface == "openai/responses" && inferred_surface(upstream) == "openai/responses" => {
            "fixed"
        }
        _ => "fallback",
    };
    (surface, mode)
}

fn inferred_key_label(keys: &[ProviderKeyRecord], model: &str) -> String {
    let mut label = String::new();
    let mut separator = false;
    for character in model.trim().chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
            if separator && !label.ends_with('-') {
                label.push('-');
            }
            label.push(character);
            separator = false;
        } else {
            separator = true;
        }
    }
    let label = label.trim_matches('-');
    let label = if label.is_empty() { "imported" } else { label };
    let label: String = label.chars().take(40).collect();
    let mut candidate = label.clone();
    let mut suffix = 2usize;
    while keys.iter().any(|key| key.name == candidate) {
        candidate = format!("{label}-{suffix}");
        suffix += 1;
    }
    candidate
}

fn redacted_extra(value: &Value, key: &str) -> Value {
    use crate::activity::logs::{is_path_key, is_secret_key};
    if is_secret_key(key) || is_path_key(key) {
        if value.is_null() || value == false || value.as_str().is_some_and(str::is_empty) {
            return value.clone();
        }
        if value.as_array().is_some_and(Vec::is_empty) {
            return json!([]);
        }
        if value.is_array() {
            return json!(["configured"]);
        }
        return json!("configured");
    }
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), redacted_extra(value, key)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| redacted_extra(value, ""))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn provider_extra(provider: &Value, keys: &[ProviderKeyRecord]) -> Value {
    let mut extra = provider.as_object().cloned().unwrap_or_default();
    for key in ["enabled", "api_base", "api_keys", "auth_accounts"] {
        extra.remove(key);
    }
    extra.insert(
        "x-young-router-relay-keys".into(),
        json!({
            "version":1,
            "slots":keys.iter().map(|key| json!({
                "id":key.id,
                "api_key_name":key.name,
                "source":key.source
            })).collect::<Vec<_>>()
        }),
    );
    redacted_extra(&Value::Object(extra), "")
}

const OWNED_MODEL_INFO_KEYS: &[&str] = &[
    "id",
    "provider",
    "route_key",
    "x-young-router-credential-route",
    "x-young-router-account-ref",
    "api_key_name",
    "x-young-router-provider-key-id",
    "x-young-router-relay-catalog-mode",
    "x-young-router-relay-source-model",
    "x-young-router-order-mode",
    "x-young-router-manual-order",
    "order",
    "supports_responses_image_generation_tool",
    "upstream_protocol_mode",
    "upstream_url_surface",
    "supported_upstream_url_surfaces",
    "x-young-router-upstream-url-surface-order",
    "x-young-router-model-enabled",
    "max_concurrency",
    "x-young-router-note",
    "max_input_tokens",
];

fn model_info_extras(info: &Value) -> serde_json::Map<String, Value> {
    let mut extras = info.as_object().cloned().unwrap_or_default();
    for key in OWNED_MODEL_INFO_KEYS {
        extras.shift_remove(*key);
    }
    redacted_extra(&Value::Object(extras), "")
        .as_object()
        .cloned()
        .unwrap_or_default()
}

struct ModelBinding {
    id: String,
    name: String,
    account_ref: String,
    configured: bool,
    health: Value,
    catalog_mode: &'static str,
    source_model_id: String,
}

fn model_binding(
    provider_name: &str,
    provider: &Value,
    row: &Value,
    auth_kind: &str,
    keys: &mut Vec<ProviderKeyRecord>,
) -> ModelBinding {
    let info = &row["model_info"];
    let params = &row["litellm_params"];
    let raw_id = scalar_string(&info["x-young-router-provider-key-id"])
        .trim()
        .to_owned();
    let raw_name = scalar_string(&info["api_key_name"]).trim().to_owned();
    let explicit = scalar_string(&params["api_key"]);
    let explicit = explicit.trim();
    let marker = unbound_model(info);
    let mut id = if marker {
        String::new()
    } else {
        raw_id.clone()
    };
    let mut name = if marker {
        String::new()
    } else {
        raw_name.clone()
    };
    let account_credential = explicit
        .strip_prefix("young-router-auth:")
        .map(str::trim)
        .filter(|account| !account.is_empty());
    if !marker && account_credential.is_none() {
        if let Some(index) = keys.iter().position(|key| !id.is_empty() && key.id == id) {
            name = keys[index].name.clone();
        } else if let Some(index) = keys
            .iter()
            .position(|key| !name.is_empty() && key.name == name)
        {
            id = keys[index].id.clone();
        } else if id.is_empty() && name.is_empty() && !explicit.is_empty() {
            if let Some(index) = keys
                .iter()
                .position(|key| !key.value.is_empty() && key.value == explicit)
            {
                id = keys[index].id.clone();
                name = keys[index].name.clone();
            } else {
                let label = inferred_key_label(keys, &scalar_string(&row["model_name"]));
                let id = stable_provider_key_id(provider_name, &label);
                keys.push(ProviderKeyRecord {
                    id: id.clone(),
                    name: label.clone(),
                    value: explicit.to_owned(),
                    source: json!({"kind":"independent"}),
                });
                name = label;
            }
        }
    }
    let selected_relay = (!id.is_empty())
        .then(|| {
            keys.iter()
                .find(|key| key.id == id)
                .is_some_and(|key| key.source["kind"] == "relay")
        })
        .unwrap_or(false);
    let configured = if !id.is_empty() {
        keys.iter()
            .find(|key| key.id == id)
            .is_some_and(|key| !key.value.trim().is_empty())
    } else if !name.is_empty() {
        keys.iter()
            .find(|key| key.name == name)
            .is_some_and(|key| !key.value.trim().is_empty())
    } else {
        !explicit.is_empty()
    };
    let health = if id.is_empty() {
        json!({"status":"independent"})
    } else if let Some(key) = keys.iter().find(|key| key.id == id) {
        if key.source["kind"] == "relay" {
            json!({"status":"linked"})
        } else {
            json!({"status":"independent"})
        }
    } else {
        json!({
            "status":"missing_provider_key",
            "detail":"The linked provider key is unavailable"
        })
    };
    let account_ref = {
        let stored = scalar_string(&info["x-young-router-account-ref"])
            .trim()
            .to_owned();
        if auth_kind == "openai_login" && id.is_empty() && name.is_empty() {
            if let Some(account) = account_credential {
                account.to_owned()
            } else if !stored.is_empty() {
                stored
            } else {
                scalar_string(&provider["auth_accounts"][0]["ref"])
                    .trim()
                    .to_owned()
            }
        } else {
            stored
        }
    };
    let source_model_id = if selected_relay {
        let model = scalar_string(&params["model"]);
        model
            .split_once('/')
            .map_or(model.clone(), |(_, model)| model.to_owned())
    } else {
        String::new()
    };
    ModelBinding {
        id,
        name,
        account_ref,
        configured,
        health,
        catalog_mode: if selected_relay {
            "relay_linked"
        } else {
            "independent"
        },
        source_model_id,
    }
}

fn deep_probe_plan(model: &Value, wire_name: &str, images: bool, videos: bool) -> Value {
    if images {
        return json!({
            "includes_degradation":false,
            "target":null,
            "protocol":"",
            "surface":"",
            "reason":"images"
        });
    }
    if videos {
        return json!({
            "includes_degradation":false,
            "target":null,
            "protocol":"",
            "surface":"",
            "reason":"videos"
        });
    }
    let tokens = upstream_tokens(wire_name);
    let claude = tokens
        .iter()
        .any(|token| matches!(token.as_str(), "claude" | "anthropic"));
    let protocol = if claude { "anthropic" } else { "openai" };
    let surface = if claude { "anthropic" } else { "openai/chat" };
    let probes = if claude {
        json!([
            "Q1", "Q2", "Q3", "Q4", "Q5", "Q6", "Q7", "Q8", "Q9", "Q10", "K1", "K2", "K3", "K4"
        ])
    } else {
        json!([
            "tok-english",
            "tok-chinese",
            "tok-code",
            "tok-emoji",
            "template-offset",
            "err-temperature",
            "err-code-family",
            "finish-vocab",
            "lp-geometry"
        ])
    };
    let engine = if claude {
        json!({
            "name":"claude-bench",
            "source":"https://github.com/young-router/young-router",
            "revision":"1",
            "staged_at":"",
            "available":true,
            "probes":probes
        })
    } else {
        json!({
            "name":"modelprint",
            "source":"https://github.com/unclecode/modelprint",
            "license":"MIT",
            "revision":"",
            "staged_at":"",
            "mode":"quick",
            "targets":[],
            "available":true,
            "official":[],
            "probes":probes
        })
    };
    let reference = &model["precision_reference"];
    let precision = reference["fingerprint"]["cells"]
        .as_object()
        .filter(|cells| !cells.is_empty())
        .map(|_| {
            json!({
                "model":scalar_string(&reference["model"]),
                "fingerprint":reference["fingerprint"]
            })
        })
        .unwrap_or(Value::Null);
    json!({
        "includes_degradation":!wire_name.trim().is_empty(),
        "target":if wire_name.trim().is_empty() { Value::Null } else { json!(wire_name) },
        "protocol":if wire_name.trim().is_empty() { "" } else { protocol },
        "surface":if wire_name.trim().is_empty() { "" } else { surface },
        "probes":if wire_name.trim().is_empty() { json!([]) } else { probes },
        "reason":if wire_name.trim().is_empty() { "protocol" } else { "" },
        "engine":engine,
        "precision_reference":precision
    })
}

fn model_id(row: &Value, index: usize) -> String {
    let id = scalar_string(&row["model_info"]["id"]);
    let id = id.trim();
    if id.is_empty() {
        format!("route-{index}")
    } else {
        id.to_owned()
    }
}

fn model_display_id(row: &Value, index: usize) -> String {
    let deployment_id = scalar_string(&row["model_info"]["id"]);
    let deployment_id = deployment_id.trim();
    if !deployment_id.is_empty() {
        return deployment_id.to_owned();
    }
    let name = scalar_string(&row["model_name"]);
    let name = name.trim();
    if name.is_empty() {
        model_id(row, index)
    } else {
        name.to_owned()
    }
}

fn model_reference_matches(row: &Value, index: usize, requested: &str) -> bool {
    requested == model_id(row, index) || requested == model_display_id(row, index)
}
fn provider_id(p: &Value) -> &str {
    p["provider_id"].as_str().unwrap_or(text(&p["provider"]))
}
fn generated_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}
fn endpoint(v: &Value) -> String {
    let Ok(mut url) = reqwest::Url::parse(text(v)) else {
        return String::new();
    };
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let path = url.path().trim_end_matches('/').to_owned();
    let root_path = path.strip_suffix("/v1").unwrap_or(&path).to_owned();
    url.set_path(&root_path);
    url.to_string().trim_end_matches('/').into()
}

fn display_upstream_model(model: &str) -> &str {
    let model = model.trim();
    match model.split_once('/') {
        Some(("openai" | "anthropic" | "chatgpt", name)) => name.trim(),
        _ => model,
    }
}

pub(crate) fn service_root(value: &Value) -> Option<String> {
    let url = reqwest::Url::parse(text(value)).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let mut parts: Vec<String> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect();
    const SUFFIXES: &[&[&str]] = &[
        &["v1", "chat", "completions"],
        &["v1", "images", "generations"],
        &["v1", "completions"],
        &["v1", "responses"],
        &["v1", "messages"],
        &["v1", "models"],
        &["chat", "completions"],
        &["images", "generations"],
        &["completions"],
        &["responses"],
        &["messages"],
        &["models"],
    ];
    if let Some(suffix) = SUFFIXES.iter().find(|suffix| {
        parts.len() >= suffix.len()
            && parts[parts.len() - suffix.len()..]
                .iter()
                .map(String::as_str)
                .eq(suffix.iter().copied())
    }) {
        parts.truncate(parts.len() - suffix.len());
    } else if parts.last().is_some_and(|part| part == "v1") {
        parts.pop();
    }
    let mut root = url.origin().ascii_serialization();
    if !parts.is_empty() {
        root.push('/');
        root.push_str(&parts.join("/"));
    }
    Some(root)
}

fn media_kind(
    model_name: &str,
    public_name: &str,
    params: &Value,
    info: &Value,
    metadata: &mut crate::model_contexts::ListingMetadata,
) -> (bool, bool) {
    if let Some(mode) = crate::config::ModelMode::parse(text(&info["mode"])) {
        let (image, video, _) = mode.media_kind();
        return (image, video);
    }
    let lower = crate::config::normalized_model_name(model_name);
    let family = |names: &[&str]| {
        names.iter().any(|name| {
            lower == *name
                || lower.starts_with(&format!("{name}-"))
                || lower.contains(&format!("-{name}-"))
                || lower.contains(&format!("-{name}"))
                || lower.contains(&format!("/{name}"))
        })
    };
    let (upstream_image, upstream_video, _) =
        crate::model_contexts::generation_kind_by_name(model_name);
    let (public_image, public_video, _) =
        crate::model_contexts::generation_kind_by_name(public_name);
    let video = family(&[
        "seedance",
        "happywan",
        "magi",
        "vidu",
        "kling",
        "grok-imagine-video",
        "muse-video",
        "musevideo",
        "muse-podcast",
        "sora",
        "veo",
        "hailuo",
        "cogvideo",
        "gemini-omni",
        "omni-fast",
        "omni-v2v",
    ]) || upstream_video
        || public_video
        || crate::model_contexts::minimax_h3_video(model_name)
        || params["mode"] == "video_generation"
        || info["mode"] == "video_generation";
    let image = !video
        && (upstream_image
            || public_image
            || family(&[
                "seedream",
                "nano-banana",
                "gpt-image",
                "dall-e",
                "imagen",
                "grok-imagine-image",
                "flux-image",
                "muse-image",
            ])
            || params["mode"] == "image_generation"
            || info["mode"] == "image_generation");
    let remembered_image =
        metadata.image_generation(public_name) || metadata.image_generation(model_name);
    let remembered_video =
        metadata.video_generation(public_name) || metadata.video_generation(model_name);
    (image || remembered_image, video || remembered_video)
}

fn managed_key_value(value: &str) -> bool {
    matches!(
        value,
        "os.environ/YOUNG_ROUTER_WORKBUDDY_KEY"
            | "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY"
            | "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KEY"
            | "os.environ/YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY"
    )
}

/// Inline credentials need the same provider and slot identities in the
/// editor snapshot and its secret operations. Only update the editor copy.
pub(crate) fn project_inline_providers(doc: &mut Value) {
    if !doc["providers"].is_null()
        && !doc["providers"]
            .as_object()
            .is_some_and(|map| map.is_empty())
    {
        return;
    }
    let Some(rows) = doc["model_list"]
        .as_array_mut()
        .filter(|rows| !rows.is_empty())
    else {
        return;
    };
    let mut number = 1;
    let unnamed = loop {
        let name = format!("provider-{number}");
        if !rows
            .iter()
            .any(|row| text(&row["model_info"]["provider"]).trim() == name)
        {
            break name;
        }
        number += 1;
    };
    let mut providers = serde_json::Map::new();
    for row in rows {
        let raw_name = scalar_string(&row["model_info"]["provider"]);
        let name = if raw_name.trim().is_empty() {
            &unnamed
        } else {
            raw_name.trim()
        };
        if !row["model_info"].is_null() && !row["model_info"].is_object() {
            continue;
        }
        row["model_info"]["provider"] = json!(name);
        let params = &row["litellm_params"];
        let new_provider = !providers.contains_key(name);
        let provider = providers.entry(name).or_insert_with(|| {
            json!({
                "enabled":true, "api_base":scalar_string(&params["api_base"]), "api_keys":[]
            })
        });
        let value = text(&params["api_key"]).trim();
        // The first row seeds a provider's default slot. Later unbound rows
        // carry a runtime credential but must not create new editor slots.
        if value.is_empty()
            || value.starts_with("young-router-auth:")
            || (!new_provider && unbound_model(&row["model_info"]))
        {
            continue;
        }
        let keys = provider_key_records(name, provider);
        let key_name = text(&row["model_info"]["api_key_name"]).trim();
        let label = if !key_name.is_empty() {
            key_name.to_owned()
        } else if let Some(key) = keys.iter().find(|key| key.value == value) {
            key.name.clone()
        } else if keys.is_empty() {
            "default".into()
        } else {
            inferred_key_label(&keys, text(&row["model_name"]))
        };
        if !keys.iter().any(|key| key.name == label) {
            provider["api_keys"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":label,"value":value}));
        }
        if !unbound_model(&row["model_info"]) {
            row["model_info"]["api_key_name"] = json!(label);
        }
    }
    doc["providers"] = Value::Object(providers);
}

pub fn summary(
    doc: &Value,
    revision: u64,
    probes: Option<&std::collections::HashMap<String, Value>>,
    config: &std::path::Path,
    settings: &crate::runtime::Runtime,
    auth: &crate::provider_auth::Runtime,
    listing_windows: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, u64>>,
    listing_lanes: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
) -> Value {
    let mut list = Vec::new();
    let mut media_metadata = crate::model_contexts::ListingMetadata::new(doc, Some(config));
    let rows = doc["model_list"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut names = doc["providers"]
        .as_object()
        .into_iter()
        .flat_map(|map| map.keys().cloned())
        .collect::<Vec<_>>();
    for row in rows {
        let name = scalar_string(&row["model_info"]["provider"])
            .trim()
            .to_owned();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    for n in names {
        let mut p_owned = doc["providers"]
            .get(n.as_str())
            .cloned()
            .unwrap_or(Value::Null);
        if !p_owned.is_object() {
            let first = rows
                .iter()
                .find(|row| scalar_string(&row["model_info"]["provider"]).trim() == n);
            let mut provider = json!({
                "enabled":true,
                "api_base":first
                    .map(|row| scalar_string(&row["litellm_params"]["api_base"]))
                    .unwrap_or_default(),
                "api_keys":[]
            });
            let secret = first
                .map(|row| scalar_string(&row["litellm_params"]["api_key"]))
                .unwrap_or_default();
            if !secret.trim().is_empty() {
                let key_name = first
                    .map(|row| scalar_string(&row["model_info"]["api_key_name"]))
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "default".into());
                provider["api_keys"] = json!([{"name":key_name,"value":secret}]);
            }
            p_owned = provider;
        }
        let p = &p_owned;
        let source = &p["x-young-router-provider-source"];
        let provider_type = source["kind"]
            .as_str()
            .filter(|kind| !kind.is_empty())
            .unwrap_or("custom");
        let relay_station_id = source["station_id"].as_str().unwrap_or("");
        let stored_auth_kind = p["x-young-router-provider-auth"]["kind"]
            .as_str()
            .filter(|kind| !kind.is_empty())
            .unwrap_or("api_key");
        let legacy_kilo = matches!(
            stored_auth_kind,
            "our_free_model_kilo" | "our-free-model-kilo" | "kilo_login"
        );
        let is_our_free_model = legacy_kilo
            || matches!(
                stored_auth_kind,
                "our_free_model_login" | "our_free_model" | "our-free-model"
            );
        let auth_kind = if is_our_free_model {
            crate::our_free_model::AUTH_KIND
        } else {
            stored_auth_kind
        };
        let mut channel = {
            let raw = p
                .get("channel")
                .filter(|value| !value.is_null())
                .or_else(|| p.get("x-young-router-provider-channel"))
                .or_else(|| {
                    p.get("extra")
                        .and_then(|extra| extra.get("x-young-router-provider-channel"))
                });
            scalar_string(raw.unwrap_or(&Value::Null))
                .trim()
                .to_ascii_lowercase()
        };
        if legacy_kilo && channel.is_empty() {
            channel = "kilo".into();
        }
        let our_free_model_provider = is_our_free_model.then(|| {
            crate::our_free_model::provider_for_channel(&channel)
                .unwrap_or(crate::our_free_model::OPEN_CODE)
        });
        let managed_provider = match auth_kind {
            "workbuddy_login" => Some(crate::workbuddy::CN),
            "workbuddy_global_login" => Some(crate::workbuddy::GLOBAL),
            crate::our_free_model::AUTH_KIND => our_free_model_provider,
            _ => None,
        };
        let mut auth_accounts = Vec::new();
        for account in p["auth_accounts"].as_array().into_iter().flatten() {
            let reference = scalar_string(&account["ref"]).trim().to_owned();
            if reference.is_empty() {
                continue;
            }
            auth_accounts.push(json!({
                "ref":reference,
                "label":scalar_string(&account["label"]).trim().chars().take(320).collect::<String>(),
                "enabled":account["enabled"] != false
            }));
        }
        if auth_accounts.is_empty() && auth_kind == "openai_login" {
            let legacy = scalar_string(&p["auth_credential_ref"]).trim().to_owned();
            if !legacy.is_empty() {
                auth_accounts.push(json!({
                    "ref":legacy,
                    "label":"",
                    "enabled":true
                }));
            }
        }
        let mut accounts = Vec::new();
        let mut login_states = Vec::new();
        if auth_kind == "openai_login" {
            for account in &auth_accounts {
                let reference = account["ref"].as_str().unwrap_or_default();
                let status = auth.projection_status(reference);
                login_states.push(status["status"].as_str().unwrap_or("signed_out").to_owned());
                accounts.push(json!({
                    "ref": account["ref"],
                    "label": account["label"],
                    "serving": account["enabled"] != false,
                    "account": status["account"].as_str().unwrap_or_default(),
                    "status": status["status"].as_str().unwrap_or("signed_out"),
                    "configured": status["configured"] == true,
                    "expires_at": status.get("expires_at").cloned().unwrap_or(Value::Null),
                    "active": status["active"] == true,
                }));
            }
        }
        let mut key_records = provider_key_records(&n, p);
        let mut models = Vec::new();
        let mut bindings = Vec::new();
        for (idx, row) in rows.iter().enumerate() {
            let info = &row["model_info"];
            if scalar_string(&info["provider"]).trim() != n {
                continue;
            }
            let params = &row["litellm_params"];
            let model_name = scalar_string(&row["model_name"]);
            let litellm_model = scalar_string(&params["model"]);
            let wire_name = litellm_model
                .split_once('/')
                .map_or(litellm_model.as_str(), |(_, model)| model)
                .trim();
            let editor_id = model_id(row, idx);
            let deployment_id = scalar_string(&info["id"]).trim().to_owned();
            let id = if deployment_id.is_empty() {
                if model_name.is_empty() {
                    editor_id.clone()
                } else {
                    model_name.clone()
                }
            } else {
                deployment_id.clone()
            };
            let binding = model_binding(&n, p, row, auth_kind, &mut key_records);
            let raw_order = info
                .get("order")
                .filter(|value| !value.is_null() && !scalar_string(value).trim().is_empty())
                .or_else(|| {
                    params
                        .get("order")
                        .filter(|value| !value.is_null() && !scalar_string(value).trim().is_empty())
                })
                .unwrap_or(&Value::Null);
            let order = order_value(raw_order).unwrap_or_else(|| json!(0));
            let manual_order = order_value(
                info.get("x-young-router-manual-order")
                    .or_else(|| info.get("manual_order"))
                    .unwrap_or(raw_order),
            )
            .unwrap_or_else(|| order.clone());
            let mut order_mode = scalar_string(&info["x-young-router-order-mode"])
                .trim()
                .to_owned();
            if order_mode.is_empty() {
                order_mode = "manual".into();
            }
            let effective_order = if order_mode == "relay_multiplier" {
                order_value(
                    info.get("effective_order")
                        .or_else(|| info.get("order"))
                        .unwrap_or(raw_order),
                )
                .unwrap_or_else(|| manual_order.clone())
            } else {
                manual_order.clone()
            };
            let model_enabled = info
                .get("x-young-router-model-enabled")
                .map(|value| bool_value(value, true))
                .or_else(|| {
                    info.get("model_enabled")
                        .map(|value| bool_value(value, true))
                })
                .or_else(|| info.get("enabled").map(|value| bool_value(value, true)))
                .unwrap_or(true)
                && row["enabled"] != false;
            let (upstream_surface, protocol_mode) = route_protocol(info, &litellm_model);
            let wire_model = litellm_model
                .split_once('/')
                .map_or(litellm_model.as_str(), |(_, model)| model)
                .trim();
            let upstream_context_window = listing_windows
                .get(managed_provider.unwrap_or(n.as_str()))
                .or_else(|| listing_windows.get(&n))
                .or_else(|| listing_windows.get(&editor_id))
                .and_then(|windows| windows.get(wire_model))
                .copied()
                .map(Value::from)
                .unwrap_or(Value::Null);
            let lane_source = if is_our_free_model {
                our_free_model_provider
                    .and_then(|provider| listing_lanes.get(provider))
                    .and_then(|lanes| lanes.get(wire_model))
                    .cloned()
                    .map(Value::from)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let (serves_images, serves_video) = media_kind(
                &litellm_model,
                &model_name,
                params,
                info,
                &mut media_metadata,
            );
            let probe_surfaces = if serves_images {
                vec!["openai/images"]
            } else if serves_video {
                vec!["openai/videos"]
            } else if auth_kind != "api_key" {
                vec![upstream_surface]
            } else {
                vec!["openai/responses", "openai/chat", "anthropic"]
            };
            let provider_base = scalar_string(&p["api_base"]).trim().to_owned();
            let route_base = scalar_string(&params["api_base"]).trim().to_owned();
            let api_base = if route_base.is_empty() || route_base == provider_base {
                String::new()
            } else {
                route_base
            };
            let mut litellm_extra = serde_json::Map::new();
            for key in [
                "rpm",
                "tpm",
                "timeout",
                "allowed_openai_params",
                "drop_params",
                "additional_drop_params",
            ] {
                if let Some(value) = params.get(key) {
                    litellm_extra.insert(key.into(), redacted_extra(value, key));
                }
            }
            let max_input_tokens = positive_int(&info["max_input_tokens"])
                .map(Value::from)
                .unwrap_or(Value::Null);
            let max_concurrency = route_concurrency(
                info.get("max_concurrency")
                    .unwrap_or(&info["x-young-router-max-concurrency"]),
            );
            let platform_probe = probes
                .and_then(|probes| probes.get(&editor_id).or_else(|| probes.get(&id)))
                .cloned()
                .unwrap_or(Value::Null);
            let image_model_metadata = info
                .get("image_model_metadata")
                .filter(|value| value.is_object())
                .map(|value| redacted_extra(value, "image_model_metadata"))
                .unwrap_or(Value::Null);
            let mut model = json!({
                "id": id,
                "editor_id": editor_id,
                "display_name": model_name,
                "name": model_name,
                "model_name": model_name,
                "public_model": model_name,
                "litellm_model": litellm_model,
                "upstream_model": display_upstream_model(&litellm_model),
                "provider": n,
                "api_base": api_base,
                "enabled": model_enabled,
                "model_enabled": model_enabled,
                "order": effective_order,
                "effective_order": effective_order,
                "order_mode": order_mode,
                "manual_order": manual_order,
                "api_key_name": binding.name,
                "provider_key_id": binding.id,
                "account_ref": binding.account_ref,
                "catalog_mode": binding.catalog_mode,
                "source_model_id": binding.source_model_id,
            });
            let extra_fields = json!({
                "credit_multiplier": info["credit_multiplier"],
                "rate": info["rate"],
                "max_concurrency": max_concurrency,
                "max_input_tokens": max_input_tokens,
                "upstream_context_window": upstream_context_window,
                "lane_source": lane_source,
                "binding_health": binding.health,
                "ssl_verify": scalar_string(&params["ssl_verify"]),
                "ssl_verify_present": params
                    .as_object()
                    .is_some_and(|params| params.contains_key("ssl_verify")),
                "deployment_id": deployment_id,
                "upstream_protocol_mode": protocol_mode,
                "upstream_url_surface": upstream_surface,
                "probe_surfaces": probe_surfaces,
                "serves_images": serves_images,
                "serves_video": serves_video,
                "model_info_extra": Value::Object(model_info_extras(info)),
            });
            let trailing_fields = json!({
                "supports_responses_image_generation_tool": bool_value(
                    &info["supports_responses_image_generation_tool"],
                    false,
                ),
                "supports_responses_image_generation_tool_present": info
                    .as_object()
                    .is_some_and(|info| info.contains_key("supports_responses_image_generation_tool")),
                "image_model_metadata": image_model_metadata,
                "litellm_extra": Value::Object(litellm_extra),
                "note": scalar_string(&info["x-young-router-note"]),
                "api_key_configured": binding.configured,
                "deep_probe": deep_probe_plan(
                    info,
                    wire_name,
                    serves_images,
                    serves_video,
                ),
                "probe": platform_probe,
            });
            model
                .as_object_mut()
                .unwrap()
                .extend(extra_fields.as_object().unwrap().clone());
            model
                .as_object_mut()
                .unwrap()
                .extend(trailing_fields.as_object().unwrap().clone());
            bindings.push(binding);
            models.push(model);
        }
        let mut keys = Vec::new();
        for key in &key_records {
            let configured = !key.value.trim().is_empty();
            let managed = managed_key_value(key.value.trim());
            let count = bindings
                .iter()
                .filter(|binding| !binding.id.is_empty() && binding.id == key.id)
                .count();
            keys.push(json!({
                "id": key.id,
                "name": key.name,
                "configured": configured,
                "model_count": count,
                "source": key.source,
                "managed": managed,
            }));
        }
        let key_names: Vec<_> = keys.iter().map(|key| key["name"].clone()).collect();
        let configured = !scalar_string(&p["api_key"]).trim().is_empty()
            || keys.iter().any(|key| key["configured"] == true);
        let provider_base = scalar_string(&p["api_base"]).trim().to_owned();
        let managed_workbuddy = matches!(auth_kind, "workbuddy_login" | "workbuddy_global_login");
        let managed_account = managed_workbuddy;
        let observed = if managed_account {
            managed_provider.and_then(|provider| crate::workbuddy::observed(config, provider))
        } else {
            None
        };
        let (managed_auth_status, managed_auth_configured) = if managed_workbuddy {
            managed_provider
                .map(|provider| crate::workbuddy::projection_status(config, provider))
                .unwrap_or(("signed_out", false))
        } else {
            ("", false)
        };
        let login_default_ref = p["x-young-router-provider-auth"]["credential_ref"]
            .as_str()
            .or_else(|| p["auth_credential_ref"].as_str())
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                accounts
                    .first()
                    .and_then(|account| account["ref"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let login_status = if auth_kind == "openai_login" && !login_default_ref.is_empty() {
            auth.projection_status(&login_default_ref)
        } else {
            json!({})
        };
        let auth_configured = if auth_kind == "openai_login" {
            login_status["configured"] == true
        } else if managed_workbuddy {
            managed_auth_configured
        } else if is_our_free_model {
            configured
        } else {
            configured
        };
        let auth_status = if auth_kind == "openai_login" {
            if login_states.iter().any(|status| status == "authorizing") {
                "authorizing"
            } else if login_states.iter().any(|status| status == "signed_in") {
                "signed_in"
            } else if login_states.iter().any(|status| status == "expired") {
                "expired"
            } else if login_states.iter().any(|status| status == "error") {
                "error"
            } else {
                "signed_out"
            }
        } else if managed_workbuddy {
            managed_auth_status
        } else if is_our_free_model {
            if configured {
                "signed_in"
            } else {
                "unsupported"
            }
        } else if auth_kind == "api_key" && auth_configured {
            "signed_in"
        } else {
            "signed_out"
        };
        let auth_active = auth_kind == "openai_login" && login_status["active"] == true;
        let auth_account = if auth_kind == "openai_login" {
            login_status["account"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        } else {
            String::new()
        };
        let observed_age = managed_provider
            .and_then(|provider| crate::workbuddy::observed_age_seconds(config, provider));
        let observed_account = observed.unwrap_or_else(|| json!({}));
        list.push(json!({
            "id": n,
            "editor_id": n,
            "name": n,
            "display_name": n,
            "auth_kind": auth_kind,
            "auth_accounts": auth_accounts,
            "auth_status": auth_status,
            "auth_configured": auth_configured,
            "auth_observed": observed_account,
            "auth_observed_seconds_ago": observed_age,
            "accounts": accounts,
            "auth_active": auth_active,
            "auth_account": auth_account,
            "provider_type": provider_type,
            "relay_station_id": relay_station_id,
            "channel": channel,
            "enabled": p["enabled"] != false,
            "endpoint": endpoint(&p["api_base"]),
            "api_base": provider_base,
            "api_key_configured": configured,
            "api_key_names": key_names,
            "model_count": models.len(),
            "models": models,
            "api_key": {"configured": configured},
            "key_states": keys,
            "extra": provider_extra(p, &key_records),
        }));
    }
    let model_contexts = crate::model_contexts::projection(doc, config, settings);
    let provider_count = list.len();
    json!({
        "providers": list,
        "provider_count": provider_count,
        "model_contexts": model_contexts,
        "model_concurrency_default": crate::model_contexts::model_concurrency_default(settings),
        "service_account_recheck_seconds": crate::workbuddy::recheck_seconds(settings),
        "revision": revision
    })
}

#[allow(dead_code)]
fn summary_legacy(
    doc: &Value,
    revision: u64,
    probes: Option<&std::collections::HashMap<String, Value>>,
    config: &std::path::Path,
    settings: &crate::runtime::Runtime,
) -> Value {
    let mut list = Vec::new();
    let mut media_metadata = crate::model_contexts::ListingMetadata::new(doc, Some(config));
    let rows = doc["model_list"].as_array().unwrap();
    let mut names = doc["providers"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys().map(String::as_str))
        .collect::<Vec<_>>();
    for r in rows {
        let n = text(&r["model_info"]["provider"]);
        if !names.contains(&n) {
            names.push(n)
        }
    }
    for n in names {
        let p = &doc["providers"][n];
        let source = &p["x-young-router-provider-source"];
        let provider_type = source["kind"]
            .as_str()
            .filter(|kind| !kind.is_empty())
            .unwrap_or("custom");
        let relay_station_id = source["station_id"].as_str().unwrap_or("");
        let auth_kind = p["x-young-router-provider-auth"]["kind"]
            .as_str()
            .filter(|kind| !kind.is_empty())
            .unwrap_or("api_key");
        let mut models = vec![];
        for (idx, row) in rows.iter().enumerate() {
            let i = &row["model_info"];
            if text(&i["provider"]) != n {
                continue;
            }
            let params = &row["litellm_params"];
            let name = &row["model_name"];
            let id = model_id(row, idx);
            let effective_order = i
                .get("effective_order")
                .or_else(|| i.get("order"))
                .cloned()
                .unwrap_or_else(|| params.get("order").cloned().unwrap_or(json!(0)));
            let model_enabled = i["x-young-router-model-enabled"]
                .as_bool()
                .or_else(|| i["model_enabled"].as_bool())
                .or_else(|| i["enabled"].as_bool())
                .unwrap_or(true)
                && row["enabled"] != false;
            let (serves_images, serves_video) = media_kind(
                text(&params["model"]),
                text(name),
                params,
                i,
                &mut media_metadata,
            );
            let protocol_mode = i["x-young-router-upstream-protocol-mode"]
                .as_str()
                .or_else(|| i["upstream_protocol_mode"].as_str())
                .filter(|mode| !mode.is_empty())
                .unwrap_or("fallback");
            let upstream_surface = i["x-young-router-upstream-url-surface"]
                .as_str()
                .or_else(|| i["upstream_url_surface"].as_str())
                .filter(|surface| !surface.is_empty())
                .unwrap_or_else(|| {
                    if text(&params["model"]).starts_with("anthropic/") {
                        "anthropic"
                    } else {
                        "openai/chat"
                    }
                });
            let probe_surfaces = if serves_images {
                vec!["openai/images"]
            } else if serves_video {
                vec!["openai/videos"]
            } else if auth_kind != "api_key" {
                vec![upstream_surface]
            } else {
                vec!["openai/responses", "openai/chat", "anthropic"]
            };
            let mut model = json!({
                "id": id,
                "editor_id": id,
                "display_name": name,
                "name": name,
                "model_name": name,
                "public_model": name,
                "litellm_model": params["model"],
                "upstream_model": display_upstream_model(text(&params["model"])),
                "provider": n,
                "api_base": endpoint(
                    if p["api_base"].as_str().is_some_and(|value| !value.is_empty()) {
                        &p["api_base"]
                    } else {
                        &params["api_base"]
                    },
                ),
                "enabled": model_enabled,
                "model_enabled": model_enabled,
                "order": effective_order,
                "effective_order": effective_order,
                "order_mode": i.get("x-young-router-order-mode").or_else(|| i.get("order_mode")).cloned().unwrap_or_else(|| json!("manual")),
                "manual_order": i.get("x-young-router-manual-order").or_else(|| i.get("manual_order")).cloned().unwrap_or_else(|| effective_order.clone()),
                "api_key_name": i["api_key_name"],
                "provider_key_id": i.get("x-young-router-provider-key-id").or_else(|| i.get("provider_key_id")).cloned().unwrap_or(Value::Null),
                "account_ref": i["account_ref"],
                "credit_multiplier": i["credit_multiplier"],
                "rate": i["rate"],
                "max_concurrency": i.get("x-young-router-max-concurrency").or_else(|| i.get("max_concurrency")).cloned().unwrap_or(Value::Null),
                "max_input_tokens": i["max_input_tokens"],
                "note": i.get("x-young-router-note").or_else(|| i.get("note")).cloned().unwrap_or(Value::Null),
                "upstream_protocol_mode": protocol_mode,
                "upstream_url_surface": upstream_surface,
                "probe_surfaces": probe_surfaces,
                "serves_images": serves_images,
                "serves_video": serves_video,
            });
            if let Some(probe) = probes.and_then(|p| p.get(&id)) {
                model["probe"] = probe.clone();
            }
            models.push(model);
        }
        let slots = p["x-young-router-relay-keys"]["slots"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let entries = p["api_keys"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let auth_accounts: Vec<_> = p["auth_accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|account| {
                account["ref"].as_str().is_some_and(|reference| {
                    !reference.is_empty()
                        && reference.len() <= 128
                        && reference
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
                })
            })
            .map(|account| {
                json!({
                    "ref": account["ref"],
                    "label": account["label"],
                    "enabled": account["enabled"] != false
                })
            })
            .collect();
        let mut keys = Vec::new();
        for label in entries.iter().map(|k| &k["name"]).chain(
            slots
                .iter()
                .map(|s| &s["api_key_name"])
                .filter(|name| !entries.iter().any(|k| &k["name"] == *name)),
        ) {
            let slot = slots.iter().find(|s| s["api_key_name"] == *label);
            let entry = entries.iter().find(|k| k["name"] == *label);
            let mut source = json!({"kind":"independent"});
            if let Some(s) = slot.filter(|s| s["source"]["kind"] == "relay") {
                source = json!({"kind":"relay","station_id":s["source"]["station_id"],"account_id":s["source"]["account_id"],"resource_id":s["source"]["resource_id"]})
            }
            let id = slot
                .map(|s| &s["id"])
                .or_else(|| entry?.get("id"))
                .unwrap_or(label);
            let configured = entry.is_some_and(|key| !text(&key["value"]).is_empty());
            let managed = entry.is_some_and(|key| managed_key_value(text(&key["value"])));
            let count = rows
                .iter()
                .filter(|r| {
                    let info = &r["model_info"];
                    info["provider"] == n
                        && info["x-young-router-provider-key-id"]
                            .as_str()
                            .map_or_else(|| info["api_key_name"] == *label, |v| v == id)
                })
                .count();
            keys.push(json!({
                "id": id,
                "name": label,
                "configured": configured,
                "model_count": count,
                "source": source,
                "managed": managed,
            }));
        }
        let key_names: Vec<_> = keys.iter().map(|key| key["name"].clone()).collect();
        let configured = keys.iter().any(|key| key["configured"] == true);
        list.push(json!({
            "id": n,
            "editor_id": n,
            "name": n,
            "display_name": n,
            "auth_kind": auth_kind,
            "auth_accounts": auth_accounts,
            "accounts": auth_accounts,
            "auth_status": "signed_out",
            "auth_active": false,
            "auth_account": "",
            "provider_type": provider_type,
            "relay_station_id": relay_station_id,
            "enabled": p["enabled"] != false,
            "endpoint": endpoint(&p["api_base"]),
            "api_base": endpoint(&p["api_base"]),
            "api_key_configured": configured,
            "api_key_names": key_names,
            "model_count": models.len(),
            "models": models,
            "api_key": {"configured": configured},
            "key_states": keys,
        }));
    }
    let model_contexts = crate::model_contexts::projection(doc, config, settings);
    let provider_count = list.len();
    json!({
        "providers": list,
        "provider_count": provider_count,
        "model_contexts": model_contexts,
        "model_concurrency_default": crate::model_contexts::model_concurrency_default(settings),
        "revision": revision
    })
}

pub fn rebuild_route_keys(doc: &mut Value) {
    let providers = doc["providers"].clone();
    let Some(rows) = doc["model_list"].as_array_mut() else {
        return;
    };
    for row in rows {
        let name = text(&row["model_name"]);
        let info = &row["model_info"];
        let params = &row["litellm_params"];
        let provider = text(&info["provider"]);
        let upstream = text(&params["model"]);
        let base = params["api_base"]
            .as_str()
            .unwrap_or(text(&providers[provider]["api_base"]));
        let host = reqwest::Url::parse(
            if base.contains("://") {
                base.to_owned()
            } else {
                format!("https://{base}")
            }
            .as_str(),
        )
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default();
        let mut parts = Vec::new();
        if !name.is_empty() {
            parts.push(format!("model={name}"))
        }
        parts.push(format!(
            "provider={}",
            if provider.is_empty() {
                "unknown-provider"
            } else {
                provider
            }
        ));
        parts.push(format!(
            "upstream={}",
            if upstream.is_empty() {
                "unknown-model"
            } else {
                upstream
            }
        ));
        if !host.is_empty() {
            parts.push(format!("host={host}"))
        }
        let key = text(&info["api_key_name"]);
        if !key.is_empty() {
            parts.push(format!("key={key}"))
        }
        let order = info.get("order").or_else(|| params.get("order"));
        if let Some(order) = order.filter(|v| !v.is_null() && v.as_str() != Some("")) {
            parts.push(format!("order={order}"))
        }
        row["model_info"]["route_key"] = json!(parts.join(" / "));
    }
}

fn update_model(row: &mut Value, p: &Value, provider: &Value) -> Result<()> {
    let previous_account = text(&row["model_info"]["x-young-router-account-ref"]).to_owned();
    let previous_key = text(&row["model_info"]["x-young-router-provider-key-id"]).to_owned();
    let upstream_changed = p.get("upstream_model").is_some() || p.get("litellm_model").is_some();
    let surface_changed = p.get("upstream_url_surface").is_some();
    let previous_upstream = text(&row["litellm_params"]["model"]).to_owned();
    let stored_previous_surface = text(&row["model_info"]["upstream_url_surface"])
        .trim()
        .to_owned();
    let previous_surface =
        if stored_previous_surface.is_empty() && !previous_upstream.trim().is_empty() {
            inferred_surface(&previous_upstream).to_owned()
        } else {
            stored_previous_surface
        };
    let next_upstream = p
        .get("upstream_model")
        .or_else(|| p.get("litellm_model"))
        .map(text)
        .unwrap_or(previous_upstream.as_str())
        .trim()
        .to_owned();
    let effective_mode = p
        .get("upstream_protocol_mode")
        .and_then(Value::as_str)
        .or_else(|| {
            row["model_info"]["upstream_protocol_mode"]
                .as_str()
                .filter(|mode| !mode.trim().is_empty())
        })
        .unwrap_or("fallback")
        .trim()
        .to_ascii_lowercase();
    if upstream_changed
        && !surface_changed
        && effective_mode == "fallback"
        && !previous_upstream.trim().is_empty()
        && previous_surface == inferred_surface(&previous_upstream)
    {
        row["model_info"]["upstream_url_surface"] = inferred_surface(&next_upstream).into();
    }
    if let Some(n) = p
        .get("model_name")
        .or_else(|| p.get("public_model"))
        .or_else(|| p.get("name"))
    {
        ensure!(!text(n).is_empty(), "missing name");
        row["model_name"] = n.clone()
    }
    if let Some(m) = p.get("upstream_model").or_else(|| p.get("litellm_model")) {
        ensure!(!text(m).is_empty(), "missing model");
        let previous = text(&row["litellm_params"]["model"]);
        if text(m) != display_upstream_model(previous) {
            row["litellm_params"]["model"] = m.clone()
        }
    }
    if let Some(order) = p.get("order") {
        row["litellm_params"]["order"] = order.clone()
    }
    for (key, field) in [
        ("order", "order"),
        ("manual_order", "x-young-router-manual-order"),
        ("max_input_tokens", "max_input_tokens"),
        ("max_concurrency", "max_concurrency"),
        ("enabled", "x-young-router-model-enabled"),
        ("model_enabled", "x-young-router-model-enabled"),
        ("note", "x-young-router-note"),
        ("account_ref", "x-young-router-account-ref"),
        ("credit_multiplier", "credit_multiplier"),
        ("rate", "rate"),
    ] {
        if let Some(v) = p.get(key) {
            if key == "note" {
                let note = v.as_str().context("Route note must be text")?;
                ensure!(
                    note.chars().count() <= 2000,
                    "Route note must be at most 2000 characters"
                );
                if note.trim().is_empty() {
                    if let Some(info) = row["model_info"].as_object_mut() {
                        info.remove(field);
                    }
                    continue;
                }
            }
            if v.is_null() {
                if let Some(info) = row["model_info"].as_object_mut() {
                    info.remove(field);
                }
            } else {
                row["model_info"][field] = v.clone()
            }
        }
    }
    if let Some(mode) = p.get("order_mode") {
        let mode = mode.as_str().context("invalid order mode")?;
        ensure!(
            matches!(mode, "manual" | "relay_multiplier"),
            "invalid order mode"
        );
        row["model_info"]["x-young-router-order-mode"] = mode.into();
    }
    if let Some(extra) = p.get("model_info_extra").and_then(Value::as_object) {
        let target = row["model_info"]
            .as_object_mut()
            .context("invalid route metadata")?;
        for (key, value) in extra {
            if !OWNED_MODEL_INFO_KEYS.contains(&key.as_str()) {
                if key == "mode" && !value.is_null() {
                    ensure!(
                        value
                            .as_str()
                            .and_then(crate::config::ModelMode::parse)
                            .is_some(),
                        "Invalid model type"
                    );
                }
                if value.is_null() {
                    target.remove(key);
                } else {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
    }
    if p.get("provider_key_id").is_some() || p.get("api_key_name").is_some() {
        bind_key(row, p, provider)?;
    }
    let route_edited = p.get("upstream_model").is_some()
        || p.get("litellm_model").is_some()
        || p.get("api_base").is_some()
        || p.get("provider_key_id").is_some()
        || p.get("api_key_name").is_some()
        || p.get("account_ref").is_some()
        || p.get("api_key").is_some();
    normalize_model_account(row, provider)?;
    let route_credential_changed = previous_account
        != text(&row["model_info"]["x-young-router-account-ref"])
        || previous_key != text(&row["model_info"]["x-young-router-provider-key-id"]);
    if route_edited && route_credential_changed && p.get("model_info_extra").is_none() {
        forget_codex_persistent(row);
    }
    for (field, allowed) in [
        (
            "upstream_url_surface",
            &["openai/chat", "openai/responses", "anthropic"][..],
        ),
        ("upstream_protocol_mode", &["fixed", "fallback"][..]),
    ] {
        if let Some(value) = p.get(field) {
            let value = value.as_str().context("invalid protocol setting")?;
            if value.is_empty() {
                row["model_info"]
                    .as_object_mut()
                    .context("invalid route metadata")?
                    .remove(field);
            } else {
                ensure!(allowed.contains(&value), "invalid protocol setting");
                row["model_info"][field] = value.into();
            }
        }
    }
    if upstream_changed || surface_changed {
        let raw_model = text(&row["litellm_params"]["model"]).to_owned();
        let surface = text(&row["model_info"]["upstream_url_surface"])
            .trim()
            .to_owned();
        let auth_kind = provider["x-young-router-provider-auth"]["kind"]
            .as_str()
            .unwrap_or("api_key");
        row["litellm_params"]["model"] = canonical_model(&raw_model, &surface, auth_kind).into();
    }
    Ok(())
}

/// One route answers with one credential.  An account-backed route therefore
/// cannot also name a custom key, and an account reference must belong to the
/// provider that owns the route (original `_normalize_model_account`).
fn normalize_model_account(row: &mut Value, provider: &Value) -> Result<()> {
    if provider["x-young-router-provider-auth"]["kind"].as_str() != Some("openai_login") {
        if let Some(info) = row["model_info"].as_object_mut() {
            info.remove("x-young-router-account-ref");
        }
        return Ok(());
    }
    let Some(info) = row["model_info"].as_object_mut() else {
        return Ok(());
    };
    let key_bound = !info
        .get("x-young-router-provider-key-id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .is_empty()
        || !info
            .get("api_key_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .is_empty();
    if key_bound {
        info.remove("x-young-router-account-ref");
        return Ok(());
    }
    let named = info
        .get("x-young-router-account-ref")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if named.is_empty() {
        info.remove("x-young-router-account-ref");
        return Ok(());
    }
    let owned = provider["auth_accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|account| account["ref"].as_str())
        .any(|reference| reference.trim() == named)
        || provider["x-young-router-provider-auth"]["credential_ref"]
            .as_str()
            .is_some_and(|reference| reference.trim() == named);
    ensure!(owned, "The selected provider account is unavailable");
    info.insert("x-young-router-account-ref".into(), json!(named));
    Ok(())
}

/// Detach routes that depend on one Relay resource before its remote key is
/// revoked. The routes remain in the provider document as disabled,
/// credential-free entries so they cannot silently start using a sibling key.
pub(crate) fn detach_relay_resource(doc: &mut Value, source: &Value) -> Result<usize> {
    let station_id = text(&source["station_id"]).trim();
    let account_id = text(&source["account_id"]).trim();
    let resource_id = text(&source["resource_id"]).trim();
    ensure!(
        !station_id.is_empty() && !account_id.is_empty() && !resource_id.is_empty(),
        "invalid Relay resource"
    );
    let targets: Vec<(String, std::collections::HashMap<String, String>)> = doc["providers"]
        .as_object()
        .context("missing providers")?
        .iter()
        .filter_map(|(provider_id, provider)| {
            let slots = provider["x-young-router-relay-keys"]["slots"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let target_slots: std::collections::HashMap<String, String> = slots
                .iter()
                .filter(|slot| {
                    slot["source"]["kind"] == "relay"
                        && slot["source"]["station_id"] == station_id
                        && slot["source"]["account_id"] == account_id
                        && slot["source"]["resource_id"] == resource_id
                })
                .filter_map(|slot| {
                    let id = text(&slot["id"]).trim();
                    (!id.is_empty())
                        .then(|| (id.to_owned(), text(&slot["api_key_name"]).to_owned()))
                })
                .collect();
            (!target_slots.is_empty()).then(|| (provider_id.clone(), target_slots))
        })
        .collect();
    let mut affected = 0;
    for (provider_id, slots) in targets {
        let provider_snapshot = doc["providers"][&provider_id].clone();
        for row in doc["model_list"]
            .as_array_mut()
            .context("missing route list")?
            .iter_mut()
            .filter(|row| {
                if row["model_info"]["provider"] != provider_id.as_str() {
                    return false;
                }
                let key_id = text(&row["model_info"]["x-young-router-provider-key-id"]).trim();
                if !key_id.is_empty() {
                    return slots.contains_key(key_id);
                }
                let key_name = text(&row["model_info"]["api_key_name"]).trim();
                slots
                    .values()
                    .any(|name| !name.is_empty() && name == key_name)
            })
        {
            update_model(row, &json!({"enabled":false}), &provider_snapshot)?;
            bind_key(
                row,
                &json!({"provider_key_id":"","api_key_name":""}),
                &provider_snapshot,
            )?;
            affected += 1;
        }
        if let Some(remote_slots) = doc["providers"][&provider_id]
            .as_object_mut()
            .and_then(|provider| provider.get_mut("x-young-router-relay-keys"))
            .and_then(|value| value.get_mut("slots"))
            .and_then(Value::as_array_mut)
        {
            remote_slots.retain(|slot| !slots.contains_key(text(&slot["id"])));
        }
    }
    rebuild_route_keys(doc);
    Ok(affected)
}

/// Follow a Relay station edit on every provider bound to that station.
///
/// The station owns the URL and display name. Providers keep only a projection
/// of that address for the LiteLLM document: an existing `/v1` surface is
/// preserved, a merged station rewrites the source identity, and a moved
/// provider drops stale persistent-Codex declarations. Route-local base URL
/// overrides are deliberately left alone, matching the original Core.
pub(crate) fn sync_relay_station_origin(
    doc: &mut Value,
    source_id: &str,
    target_id: &str,
    origin: &str,
    station_name: &str,
) -> Result<usize> {
    let source_id = source_id.trim();
    let target_id = target_id.trim();
    let origin = origin.trim().trim_end_matches('/');
    ensure!(
        !source_id.is_empty() && !target_id.is_empty() && !origin.is_empty(),
        "Relay station is unavailable"
    );
    let station_name = station_name.trim();
    ensure!(
        !station_name.contains(char::is_control),
        "Relay station is unavailable"
    );

    let original = doc["providers"]
        .as_object()
        .context("missing providers")?
        .clone();
    let mut changed = 0usize;
    for (source_key, raw_provider) in original {
        let source = &raw_provider["x-young-router-provider-source"];
        if source["kind"] != "relay" || source["station_id"] != source_id {
            continue;
        }

        let current_base = raw_provider
            .get("api_base")
            .or_else(|| raw_provider.get("endpoint"))
            .map(text)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let current_url = if current_base.contains("://") {
            current_base.clone()
        } else {
            format!("https://{}", current_base.trim_start_matches('/'))
        };
        let has_v1 = reqwest::Url::parse(&current_url).ok().is_some_and(|url| {
            url.path()
                .trim_end_matches('/')
                .to_ascii_lowercase()
                .ends_with("/v1")
        });
        let next_base = if has_v1 {
            format!("{origin}/v1")
        } else {
            origin.to_owned()
        };
        let next_key = if station_name.is_empty() {
            source_key.clone()
        } else {
            station_name.to_owned()
        };

        if next_key != source_key
            && doc["providers"]
                .as_object()
                .is_some_and(|providers| providers.contains_key(&next_key))
        {
            bail!("A provider with this name already exists");
        }

        let moved = next_base != current_base || target_id != source_id;
        let mut provider = raw_provider;
        provider["api_base"] = next_base.clone().into();
        provider["x-young-router-provider-source"] = json!({
            "kind": "relay",
            "station_id": target_id,
        });
        if let Some(object) = provider.as_object_mut() {
            object.remove("relay_station_id");
        }

        if let Some(rows) = doc["model_list"].as_array_mut() {
            for row in rows {
                if row["model_info"]["provider"] != source_key.as_str() {
                    continue;
                }
                row["model_info"]["provider"] = next_key.clone().into();
                if moved {
                    forget_codex_persistent(row);
                }
            }
        }

        if let Some(providers) = doc["providers"].as_object_mut() {
            providers.remove(&source_key);
            providers.insert(next_key, provider);
        }
        changed += 1;
    }
    if changed > 0 {
        rebuild_route_keys(doc);
    }
    Ok(changed)
}

fn dependency_resources(resources: &Value) -> Result<Vec<Value>> {
    let values = if let Some(items) = resources.get("resources") {
        items
            .as_array()
            .context("Relay dependency resources are invalid")?
    } else if let Some(items) = resources.as_array() {
        items.as_slice()
    } else {
        std::slice::from_ref(resources)
    };
    let mut parsed = Vec::with_capacity(values.len());
    for value in values {
        let station_id = text(&value["station_id"]).trim();
        let account_id = text(&value["account_id"]).trim();
        let resource_id = text(&value["resource_id"]).trim();
        ensure!(
            !station_id.is_empty() && !account_id.is_empty() && !resource_id.is_empty(),
            "Relay dependency resources are invalid"
        );
        parsed.push(json!({
            "station_id":station_id,
            "account_id":account_id,
            "resource_id":resource_id,
        }));
    }
    Ok(parsed)
}

fn dependency_source_matches(source: &Value, resources: &[Value]) -> bool {
    source["kind"] == "relay"
        && resources.iter().any(|resource| {
            text(&source["station_id"]) == text(&resource["station_id"])
                && text(&source["account_id"]) == text(&resource["account_id"])
                && text(&source["resource_id"]) == text(&resource["resource_id"])
        })
}

fn dependency_bound_key(
    row: &Value,
    keys: &[ProviderKeyRecord],
    target_ids: &std::collections::HashSet<String>,
) -> Option<String> {
    let info = &row["model_info"];
    let model_key_id = {
        let primary = text(&info["x-young-router-provider-key-id"]);
        if primary.trim().is_empty() {
            text(&info["provider_key_id"])
        } else {
            primary
        }
    };
    let model_key_id = model_key_id.trim();
    if !model_key_id.is_empty() {
        if target_ids.contains(model_key_id) {
            return Some(model_key_id.to_owned());
        }
        if keys.iter().any(|key| key.id == model_key_id) {
            return None;
        }
    }
    let model_key_name = text(&info["api_key_name"]);
    let model_key_name = model_key_name.trim();
    if model_key_name.is_empty() {
        return None;
    }
    keys.iter()
        .find(|key| key.name == model_key_name)
        .filter(|key| target_ids.contains(&key.id))
        .map(|key| key.id.clone())
}

fn unique_detached_key_name(keys: &[ProviderKeyRecord], preferred: &str) -> String {
    let base = {
        let value = preferred.trim();
        if value.is_empty() {
            "independent"
        } else {
            value
        }
    };
    if !keys.iter().any(|key| key.name == base) {
        return base.to_owned();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !keys.iter().any(|key| key.name == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn append_independent_key(provider: &mut Value, name: &str, value: &str, id: &str) -> Result<()> {
    if provider["api_keys"].is_null() {
        provider["api_keys"] = json!([]);
    }
    provider["api_keys"]
        .as_array_mut()
        .context("invalid provider keys")?
        .push(json!({"id":id,"name":name,"value":value}));
    if provider["x-young-router-relay-keys"].is_null() {
        provider["x-young-router-relay-keys"] = json!({"version":1,"slots":[]});
    }
    let relay_keys = provider["x-young-router-relay-keys"]
        .as_object_mut()
        .context("invalid provider key slots")?;
    relay_keys["version"] = 1.into();
    let slots = relay_keys
        .entry("slots")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("invalid provider key slots")?;
    slots.push(json!({
        "id":id,
        "api_key_name":name,
        "source":{"kind":"independent"},
    }));
    Ok(())
}

fn remove_provider_key(provider: &mut Value, key: &ProviderKeyRecord) {
    if let Some(slots) = provider["x-young-router-relay-keys"]["slots"].as_array_mut() {
        slots.retain(|slot| {
            let id = text(&slot["id"]);
            let name = text(&slot["api_key_name"]);
            !(id.trim() == key.id || (id.trim().is_empty() && name == key.name))
        });
    }
    if let Some(entries) = provider["api_keys"].as_array_mut() {
        entries.retain(|entry| {
            let id = text(&entry["id"]);
            let name = text(&entry["name"]);
            !(name == key.name || (!id.trim().is_empty() && id.trim() == key.id))
        });
    }
}

fn sync_primary_provider_key(provider: &mut Value) {
    let first = provider["api_keys"]
        .as_array()
        .and_then(|keys| keys.first())
        .and_then(|key| key.get("value"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    provider["api_key"] = first.into();
}

fn rebind_target<'a>(
    rebind: Option<&Value>,
    old: &ProviderKeyRecord,
    all: &'a [(String, Vec<ProviderKeyRecord>)],
) -> Option<(String, ProviderKeyRecord)> {
    let requested = match rebind {
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(Value::Object(map)) => {
            let chosen = map
                .get(&old.id)
                .or_else(|| map.get(text(&old.source["resource_id"])))
                .or_else(|| map.get("provider_key_id"));
            chosen
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned()
        }
        _ => String::new(),
    };
    if requested.is_empty() || requested == old.id {
        return None;
    }
    for (provider_id, keys) in all {
        if let Some(key) = keys.iter().find(|key| key.id == requested)
            && key.source["kind"] == "relay"
            && !key.value.trim().is_empty()
        {
            return Some((provider_id.clone(), key.clone()));
        }
    }
    None
}

/// Apply the original Core's provider-side policy for a relay key deletion or
/// detach. The relay domain owns the journal; this function keeps the provider
/// document, its materialized keys, and every bound route in the same state.
pub(crate) fn apply_relay_dependency_policy(
    doc: &mut Value,
    resources: &Value,
    policy: &str,
    rebind: Option<&Value>,
) -> Result<Value> {
    let policy_name = policy.trim().to_ascii_lowercase();
    ensure!(
        matches!(
            policy_name.as_str(),
            "delete" | "detach" | "detach_disabled" | "rebind"
        ),
        "Relay dependency policy is invalid"
    );
    let resources = dependency_resources(resources)?;
    let providers = doc["providers"]
        .as_object()
        .context("Provider/model configuration is invalid")?
        .clone();
    let all_keys: Vec<(String, Vec<ProviderKeyRecord>)> = providers
        .keys()
        .map(|provider_id| {
            (
                provider_id.clone(),
                provider_key_records(provider_id, &providers[provider_id]),
            )
        })
        .collect();
    let target_keys: Vec<(String, ProviderKeyRecord)> = all_keys
        .iter()
        .flat_map(|(provider_id, keys)| {
            keys.iter()
                .filter(|key| dependency_source_matches(&key.source, &resources))
                .cloned()
                .map(|key| (provider_id.clone(), key))
        })
        .collect();
    let target_ids: std::collections::HashSet<String> =
        target_keys.iter().map(|(_, key)| key.id.clone()).collect();

    let mut affected_models = Vec::new();
    if let Some(rows) = doc["model_list"].as_array() {
        for row in rows {
            let provider_id = text(&row["model_info"]["provider"]);
            let Some((_, keys)) = all_keys.iter().find(|(name, _)| name == &provider_id) else {
                continue;
            };
            let Some(key_id) = dependency_bound_key(row, keys, &target_ids) else {
                continue;
            };
            affected_models.push(json!({
                "provider_id":provider_id,
                "model_id":text(&row["model_info"]["id"]),
                "model_name":text(&row["model_name"]),
                "provider_key_id":key_id,
                "catalog_mode":"relay_linked",
                "order_mode":row["model_info"]["x-young-router-order-mode"]
                    .as_str()
                    .unwrap_or("manual"),
            }));
        }
    }
    let mut result = json!({
        "policy":policy_name,
        "provider_key_count":target_keys.len(),
        "affected_models":affected_models,
        "deleted_models":0,
        "detached_models":0,
        "disabled_detached_models":0,
        "rebound_models":0,
        "issues":[],
    });
    if target_ids.is_empty() {
        return Ok(result);
    }

    let mut issues = Vec::new();
    if policy_name == "detach" {
        for (_, key) in &target_keys {
            if key.value.trim().is_empty() {
                issues.push(json!({
                    "code":"missing_materialized_key",
                    "provider_key_id":key.id,
                    "source":key.source,
                }));
            }
        }
    }
    let mut rebinds: std::collections::HashMap<String, (String, ProviderKeyRecord)> =
        std::collections::HashMap::new();
    if policy_name == "rebind" {
        for (_, key) in &target_keys {
            if let Some(target) = rebind_target(rebind, key, &all_keys) {
                rebinds.insert(key.id.clone(), target);
            } else {
                issues.push(json!({
                    "code":"missing_rebind_target",
                    "provider_key_id":key.id,
                    "source":key.source,
                }));
            }
        }
    }
    if !issues.is_empty() {
        result["issues"] = issues.into();
        return Ok(result);
    }

    let mut detached: std::collections::HashMap<String, (String, ProviderKeyRecord)> =
        std::collections::HashMap::new();
    let mut updated_providers = providers.clone();
    if policy_name == "detach" {
        for (provider_id, old) in &target_keys {
            let keys = &all_keys
                .iter()
                .find(|(name, _)| name == provider_id)
                .map(|(_, keys)| keys)
                .unwrap();
            let name = unique_detached_key_name(keys, &format!("{}-independent", old.name));
            let id = format!("provider-slot-{}", uuid::Uuid::new_v4().simple());
            append_independent_key(&mut updated_providers[provider_id], &name, &old.value, &id)?;
            detached.insert(
                old.id.clone(),
                (
                    provider_id.clone(),
                    ProviderKeyRecord {
                        id,
                        name,
                        value: old.value.clone(),
                        source: json!({"kind":"independent"}),
                    },
                ),
            );
        }
    }

    let mut deleted_models = 0usize;
    let mut detached_models = 0usize;
    let mut disabled_detached_models = 0usize;
    let mut rebound_models = 0usize;
    let model_list = doc["model_list"]
        .take()
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut next_rows = Vec::with_capacity(model_list.len());
    for mut row in model_list {
        let provider_id = text(&row["model_info"]["provider"]);
        let keys = all_keys
            .iter()
            .find(|(name, _)| name == &provider_id)
            .map(|(_, keys)| keys.as_slice())
            .unwrap_or_default();
        let Some(key_id) = dependency_bound_key(&row, keys, &target_ids) else {
            next_rows.push(row);
            continue;
        };
        match policy_name.as_str() {
            "delete" => {
                deleted_models += 1;
            }
            "detach_disabled" => {
                let provider_snapshot = providers[provider_id].clone();
                update_model(&mut row, &json!({"enabled":false}), &provider_snapshot)?;
                bind_key(
                    &mut row,
                    &json!({"provider_key_id":"","api_key_name":""}),
                    &provider_snapshot,
                )?;
                let order = row["model_info"]
                    .get("effective_order")
                    .or_else(|| row["model_info"].get("order"))
                    .or_else(|| row["litellm_params"].get("order"))
                    .cloned()
                    .unwrap_or(json!(0));
                row["model_info"]["model_enabled"] = false.into();
                row["model_info"]["x-young-router-order-mode"] = "manual".into();
                row["model_info"]["x-young-router-manual-order"] = order.clone();
                row["model_info"]["effective_order"] = order.clone();
                row["litellm_params"]["order"] = order;
                disabled_detached_models += 1;
                next_rows.push(row);
            }
            "detach" => {
                let (target_provider, target_key) = detached[&key_id].clone();
                let provider_snapshot = updated_providers[&target_provider].clone();
                bind_key(
                    &mut row,
                    &json!({
                        "provider_key_id":target_key.id,
                        "api_key_name":target_key.name,
                    }),
                    &provider_snapshot,
                )?;
                let order = row["model_info"]
                    .get("effective_order")
                    .or_else(|| row["model_info"].get("order"))
                    .or_else(|| row["litellm_params"].get("order"))
                    .cloned()
                    .unwrap_or(json!(0));
                row["model_info"]["x-young-router-order-mode"] = "manual".into();
                row["model_info"]["x-young-router-manual-order"] = order.clone();
                row["model_info"]["effective_order"] = order.clone();
                row["litellm_params"]["order"] = order;
                detached_models += 1;
                next_rows.push(row);
            }
            "rebind" => {
                let Some((target_provider, target_key)) = rebinds.get(&key_id).cloned() else {
                    next_rows.push(row);
                    continue;
                };
                row["model_info"]["provider"] = target_provider.clone().into();
                if let Some(params) = row["litellm_params"].as_object_mut() {
                    params.remove("api_base");
                }
                let provider_snapshot = providers[&target_provider].clone();
                bind_key(
                    &mut row,
                    &json!({
                        "provider_key_id":target_key.id,
                        "api_key_name":target_key.name,
                    }),
                    &provider_snapshot,
                )?;
                forget_codex_persistent(&mut row);
                if row["model_info"]["x-young-router-order-mode"] == "relay_multiplier" {
                    row["model_info"]["effective_order"] = Value::Null;
                }
                rebound_models += 1;
                next_rows.push(row);
            }
            _ => unreachable!(),
        }
    }
    doc["model_list"] = next_rows.into();

    for (provider_id, key) in &target_keys {
        remove_provider_key(&mut updated_providers[provider_id], key);
    }
    for provider in updated_providers.values_mut() {
        sync_primary_provider_key(provider);
    }
    doc["providers"] = updated_providers.into();
    rebuild_route_keys(doc);
    result["deleted_models"] = deleted_models.into();
    result["detached_models"] = detached_models.into();
    result["disabled_detached_models"] = disabled_detached_models.into();
    result["rebound_models"] = rebound_models.into();
    Ok(result)
}

fn bind_key(row: &mut Value, patch: &Value, provider: &Value) -> Result<()> {
    let slots = provider["x-young-router-relay-keys"]["slots"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let keys = provider["api_keys"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let requested = text(&patch["provider_key_id"]);
    let named = text(&patch["api_key_name"]);
    ensure!(
        ["provider_key_id", "api_key_name"]
            .iter()
            .all(|field| patch.get(field).is_none_or(Value::is_string)),
        "invalid key selection"
    );
    let info = row["model_info"]
        .as_object_mut()
        .context("invalid route metadata")?;
    info.remove("x-young-router-provider-key-id");
    info.remove("api_key_name");
    if named.is_empty() && requested.is_empty() {
        row["litellm_params"]
            .as_object_mut()
            .context("invalid route parameters")?
            .remove("api_key");
        return Ok(());
    }
    let slot = slots.iter().find(|s| {
        if requested.is_empty() {
            s["api_key_name"] == named
        } else {
            s["id"] == requested
        }
    });
    let key = keys
        .iter()
        .find(|k| {
            if let Some(slot) = slot {
                k["name"] == slot["api_key_name"]
            } else if requested.is_empty() {
                k["name"] == named
            } else {
                k["id"] == requested
            }
        })
        .context("unknown provider key")?;
    ensure!(
        named.is_empty() || key["name"] == named,
        "conflicting key selection"
    );
    if let Some(id) = slot.and_then(|s| s.get("id")).or_else(|| key.get("id")) {
        info.insert("x-young-router-provider-key-id".into(), id.clone());
    }
    info.insert("api_key_name".into(), key["name"].clone());
    row["litellm_params"]["api_key"] = key["value"].clone();
    Ok(())
}

fn update_public_references(doc: &mut Value, old: &str, new: Option<&str>) -> Result<()> {
    let renamed = std::collections::HashMap::from([(old.to_owned(), new)]);
    let rows = doc["model_list"].take();
    let result = crate::package::providers::restate_groups(
        doc,
        rows.as_array().context("missing route list")?,
        &renamed,
    );
    doc["model_list"] = rows;
    result.map_err(|(_, message)| anyhow::anyhow!(message))
}

fn api_key_name(value: &str) -> Result<String> {
    let name = value.trim();
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && !name.contains('\x1f')
            && !name.contains(['\0', '\r', '\n']),
        "An API key name is required"
    );
    Ok(name.to_owned())
}

fn add_pending_key(provider: &mut Value, name: &str, credential: &str) -> Result<()> {
    let name = api_key_name(name)?;
    ensure!(
        provider["x-young-router-provider-auth"]["kind"]
            .as_str()
            .is_none_or(|kind| kind == "api_key"),
        "Account login is managed in Service Provider Management"
    );
    if provider["api_keys"].is_null() {
        provider["api_keys"] = json!([]);
    }
    if provider["x-young-router-relay-keys"].is_null() {
        provider["x-young-router-relay-keys"] = json!({"version":1,"slots":[]});
    }
    let keys_existing = provider["api_keys"]
        .as_array()
        .context("invalid provider keys")?;
    let slots_existing = provider["x-young-router-relay-keys"]["slots"]
        .as_array()
        .context("invalid key slots")?;
    ensure!(
        !keys_existing.iter().any(|key| text(&key["name"]) == name)
            && !slots_existing
                .iter()
                .any(|slot| text(&slot["api_key_name"]) == name),
        "duplicate key name"
    );
    provider["api_keys"]
        .as_array_mut()
        .context("invalid provider keys")?
        .push(json!({"name":name,"value":credential}));
    provider["x-young-router-relay-keys"]["slots"]
        .as_array_mut()
        .context("invalid key slots")?
        .push(json!({
            "api_key_name":name,
            "id":uuid::Uuid::new_v4().simple().to_string(),
            "source":{"kind":"independent"}
        }));
    Ok(())
}

fn new_provider_keys(entry: &Value, pending: Option<&str>, initial_name: &str) -> Result<Value> {
    let mut keys = entry
        .get("api_keys")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_array()
                .context("invalid provider keys")
                .map(|rows| rows.to_vec())
        })
        .transpose()?
        .unwrap_or_default();
    if let Some(value) = entry.get("api_keys")
        && !value.is_null()
        && !value.is_array()
    {
        bail!("invalid provider keys");
    }
    let create_default = entry["create_default_api_key"] == true;
    if pending.is_some()
        || create_default
            && !entry
                .as_object()
                .is_some_and(|o| o.contains_key("api_keys"))
    {
        if keys.is_empty() {
            keys.push(json!({"name":initial_name,"value":""}));
        }
    }
    let mut normalized = Vec::new();
    let mut slots = Vec::new();
    for (index, key) in keys.into_iter().enumerate() {
        let object = key.as_object().context("invalid provider key")?;
        let raw_name = text(&object["name"]);
        let name = if raw_name.trim().is_empty() {
            if index == 0 {
                initial_name.to_owned()
            } else {
                String::new()
            }
        } else {
            raw_name.to_owned()
        };
        let name = api_key_name(&name)?;
        ensure!(
            !normalized
                .iter()
                .any(|row: &Value| text(&row["name"]) == name),
            "duplicate key name"
        );
        let value = object
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        normalized.push(json!({"name":name,"value":value}));
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(|id| id.trim().to_owned())
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        slots.push(json!({
            "api_key_name":name,
            "id":id,
            "source":{"kind":"independent"}
        }));
    }
    if let Some(credential) = pending {
        normalized[0]["value"] = credential.into();
    }
    Ok(json!({"api_keys":normalized,"slots":slots}))
}

fn replace_provider_document(doc: &mut Value, payload: &Value) -> Result<()> {
    let (config_text, disabled_text) = if let Some(document) = payload.get("document") {
        let document = document
            .as_object()
            .context("Provider/model configuration is invalid")?;
        ensure!(
            document.len() == 2
                && document.contains_key("config")
                && document.contains_key("disabled"),
            "Provider/model configuration is invalid"
        );
        let config = document["config"]
            .as_str()
            .context("Provider/model configuration is invalid")?;
        let disabled = match &document["disabled"] {
            Value::Null => None,
            Value::String(text) => Some(text.as_str()),
            _ => bail!("Provider/model configuration is invalid"),
        };
        (config, disabled)
    } else {
        let config = payload
            .get("config")
            .or_else(|| payload.get("config_text"))
            .or_else(|| payload.get("raw_yaml"))
            .or_else(|| payload.get("text"))
            .and_then(Value::as_str)
            .context("Provider/model YAML must be text")?;
        let disabled = match payload
            .get("disabled")
            .or_else(|| payload.get("disabled_text"))
        {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.as_str()),
            Some(_) => bail!("Provider/model configuration is invalid"),
        };
        (config, disabled)
    };
    let mut next = crate::config::Config::parse_draft(config_text)
        .context("Provider/model configuration is invalid")?
        .doc;
    if let Some(disabled) = disabled_text {
        let side: Value =
            serde_yaml::from_str(disabled).context("Provider/model configuration is invalid")?;
        if let Some(rows) = side.get("disabled_model_list") {
            let rows = rows
                .as_array()
                .context("Provider/model configuration is invalid")?;
            for mut row in rows.iter().cloned() {
                ensure!(
                    row["model_name"].is_string() && row["litellm_params"]["model"].is_string(),
                    "Provider/model configuration is invalid"
                );
                row["model_info"]["x-young-router-model-enabled"] = false.into();
                next["model_list"]
                    .as_array_mut()
                    .context("Provider/model configuration is invalid")?
                    .push(row);
            }
        }
    }
    *doc = next;
    rebuild_route_keys(doc);
    Ok(())
}

fn selected_identifier<'a>(payload: &'a Value, fields: &[&str]) -> Option<&'a Value> {
    fields
        .iter()
        .find_map(|field| payload.get(*field).filter(|value| !value.is_null()))
}

fn provider_key_for_payload(doc: &Value, payload: &Value) -> Result<String> {
    let providers = doc["providers"]
        .as_object()
        .context("Provider/model configuration is invalid")?;
    let selected =
        selected_identifier(payload, &["provider_id", "provider", "name", "id", "index"])
            .context("The selected provider is unavailable")?;
    let selected = selected
        .as_object()
        .and_then(|value| value.get("id").or_else(|| value.get("name")))
        .unwrap_or(selected);
    if let Some(index) = selected.as_i64() {
        ensure!(
            index >= 0 && (index as usize) < providers.len(),
            "The selected provider is unavailable"
        );
        return providers
            .keys()
            .nth(index as usize)
            .cloned()
            .context("The selected provider is unavailable");
    }
    let requested = selected
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("The selected provider is unavailable")?;
    if providers.contains_key(requested) {
        return Ok(requested.to_owned());
    }
    providers
        .keys()
        .find(|name| name.trim() == requested)
        .cloned()
        .context("The selected provider is unavailable")
}

fn provider_route_indices(rows: &[Value], provider: &str) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| text(&row["model_info"]["provider"]) == provider)
        .map(|(index, _)| index)
        .collect()
}

fn payload_model_index(rows: &[Value], provider: &str, payload: &Value) -> Result<usize> {
    let indices = provider_route_indices(rows, provider);
    ensure!(!indices.is_empty(), "unknown route");
    let selected = selected_identifier(
        payload,
        &["model_id", "deployment_id", "model_name", "model", "index"],
    )
    .context("unknown route")?;
    let selected = selected
        .as_object()
        .and_then(|value| {
            value
                .get("deployment_id")
                .or_else(|| value.get("model_name"))
                .or_else(|| value.get("id"))
        })
        .unwrap_or(selected);
    if let Some(index) = selected.as_i64() {
        ensure!(
            index >= 0 && (index as usize) < indices.len(),
            "unknown route"
        );
        return Ok(indices[index as usize]);
    }
    let requested = selected
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("unknown route")?;
    for index in &indices {
        if model_reference_matches(&rows[*index], *index, requested) {
            return Ok(*index);
        }
    }
    let folded = requested.to_lowercase();
    let matches: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|index| text(&rows[*index]["model_name"]).to_lowercase() == folded)
        .collect();
    ensure!(
        matches.len() == 1,
        if matches.len() > 1 {
            "Several routes serve this public model; select one by its route id"
        } else {
            "unknown route"
        }
    );
    Ok(matches[0])
}

fn integer_index(value: &Value, length: usize, label: &str) -> Result<Option<usize>> {
    let Some(index) = value.as_i64() else {
        return Ok(None);
    };
    ensure!(
        index >= 0 && (index as usize) < length,
        if label == "provider" {
            "The selected provider is unavailable"
        } else {
            "The selected model is unavailable"
        }
    );
    Ok(Some(index as usize))
}

fn move_destination(source: usize, length: usize, payload: &Value) -> Result<usize> {
    if let Some(destination) = payload.get("to").or_else(|| payload.get("destination"))
        && let Some(index) = integer_index(destination, length, "destination")?
    {
        return Ok(index);
    }
    match payload.get("direction").and_then(Value::as_str) {
        Some("up") => Ok(source.saturating_sub(1)),
        Some("down") => Ok((source + 1).min(length.saturating_sub(1))),
        _ => bail!("A move destination is required"),
    }
}

fn move_provider(doc: &mut Value, payload: &Value) -> Result<()> {
    let providers = doc["providers"].as_object().context("missing providers")?;
    let source = match payload.get("from").or_else(|| payload.get("source")) {
        Some(value) if value.as_i64().is_some() => {
            integer_index(value, providers.len(), "provider")?
                .context("The selected provider is unavailable")?
        }
        _ => {
            let key = provider_key_for_payload(doc, payload)?;
            providers
                .keys()
                .position(|candidate| candidate == &key)
                .context("The selected provider is unavailable")?
        }
    };
    let source_provider = &doc["providers"]
        .as_object()
        .context("missing providers")?
        .values()
        .nth(source)
        .context("The selected provider is unavailable")?;
    ensure!(
        source_provider["x-young-router-provider-auth"]["kind"]
            .as_str()
            .is_none_or(|kind| kind == "api_key"),
        "Login providers are managed in Service Provider Management"
    );
    let destination = move_destination(source, providers.len(), payload)?;
    if destination == source {
        return Ok(());
    }
    let mut entries: Vec<(String, Value)> = doc["providers"]
        .as_object()
        .context("missing providers")?
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let item = entries.remove(source);
    entries.insert(destination, item);
    doc["providers"] = Value::Object(entries.into_iter().collect());
    Ok(())
}

fn move_model(doc: &mut Value, payload: &Value) -> Result<()> {
    let provider = provider_key_for_payload(doc, payload)?;
    let rows = doc["model_list"].as_array().context("missing route list")?;
    let indices = provider_route_indices(rows, &provider);
    ensure!(!indices.is_empty(), "unknown route");
    let source = match payload.get("from").or_else(|| payload.get("source")) {
        Some(value) if value.as_i64().is_some() => {
            let local = integer_index(value, indices.len(), "model")?
                .context("The selected model is unavailable")?;
            indices[local]
        }
        _ => payload_model_index(rows, &provider, payload)?,
    };
    let local_source = indices
        .iter()
        .position(|index| *index == source)
        .context("The selected model is unavailable")?;
    let local_destination = move_destination(local_source, indices.len(), payload)?;
    if local_destination == local_source {
        return Ok(());
    }
    let mut rows = doc["model_list"].take();
    let rows = rows.as_array_mut().context("missing route list")?;
    let moved = rows.remove(source);
    let remaining: Vec<usize> = provider_route_indices(rows, &provider);
    let insertion = if local_destination < remaining.len() {
        remaining[local_destination]
    } else {
        remaining
            .last()
            .map_or(rows.len(), |last| last.saturating_add(1))
    };
    rows.insert(insertion, moved);
    doc["model_list"] = rows.clone().into();
    Ok(())
}

fn clear_provider_keys(doc: &mut Value, payload: &Value) -> Result<()> {
    let provider_id = provider_key_for_payload(doc, payload)?;
    let provider = doc["providers"]
        .get_mut(&provider_id)
        .filter(|provider| provider.is_object())
        .context("unknown provider")?;
    ensure!(
        provider["x-young-router-provider-auth"]["kind"]
            .as_str()
            .is_none_or(|kind| matches!(kind, "api_key" | "openai_login")),
        "Provider keys are unavailable for account login"
    );
    let old_values: std::collections::HashSet<String> = provider["api_keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|key| key["value"].as_str())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .collect();
    provider["api_keys"] = json!([]);
    provider["api_key"] = json!("");
    provider["x-young-router-relay-keys"] = json!({"version":1,"slots":[]});
    for row in doc["model_list"]
        .as_array_mut()
        .context("missing model list")?
        .iter_mut()
        .filter(|row| row["model_info"]["provider"] == provider_id)
    {
        forget_codex_persistent(row);
        let info = &row["model_info"];
        let bound = !text(&info["api_key_name"]).is_empty()
            || !text(&info["x-young-router-provider-key-id"]).is_empty()
            || old_values.contains(text(&row["litellm_params"]["api_key"]));
        if bound {
            row["litellm_params"]
                .as_object_mut()
                .context("invalid route parameters")?
                .remove("api_key");
        }
    }
    rebuild_route_keys(doc);
    Ok(())
}

fn discard_added_models(doc: &mut Value, payload: &Value, baseline: Option<&str>) -> Result<()> {
    let provider = provider_key_for_payload(doc, payload)?;
    let selected = payload["model_ids"]
        .as_array()
        .context("Models must be a list")?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .context("Models must be a list")
        })
        .collect::<Result<std::collections::HashSet<_>>>()?;
    let baseline = baseline.context("Provider/model configuration is invalid")?;
    let saved_doc: Value =
        serde_yaml::from_str(baseline).context("Provider/model configuration is invalid")?;
    let saved: std::collections::HashSet<String> = saved_doc["model_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["model_info"]["id"].as_str())
        .map(|id| id.trim().to_ascii_lowercase())
        .filter(|id| !id.is_empty())
        .collect();
    let before_names: std::collections::BTreeSet<String> = doc["model_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["model_name"].as_str().map(str::to_owned))
        .collect();
    let rows = doc["model_list"]
        .as_array_mut()
        .context("missing route list")?;
    let mut index = 0usize;
    rows.retain(|row| {
        let current_index = index;
        index += 1;
        if row["model_info"]["provider"] != provider {
            return true;
        }
        let id = text(&row["model_info"]["id"]).to_ascii_lowercase();
        let selected_here = selected.contains(&model_id(row, current_index))
            || selected.contains(&model_display_id(row, current_index));
        !(selected_here && !saved.contains(&id))
    });
    let after_names: std::collections::BTreeSet<String> = doc["model_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["model_name"].as_str().map(str::to_owned))
        .collect();
    for name in before_names.difference(&after_names) {
        update_public_references(doc, name, None)?;
    }
    rebuild_route_keys(doc);
    Ok(())
}

fn selected_key_record(row: &Value, records: &[ProviderKeyRecord]) -> Option<ProviderKeyRecord> {
    let info = &row["model_info"];
    let key_id = text(&info["x-young-router-provider-key-id"]).trim();
    let key_name = text(&info["api_key_name"]).trim();
    if !key_id.is_empty()
        && let Some(key) = records.iter().find(|key| key.id == key_id)
    {
        return Some(key.clone());
    }
    if !key_name.is_empty() {
        return records.iter().find(|key| key.name == key_name).cloned();
    }
    if !key_id.is_empty() {
        return None;
    }
    let explicit = text(&row["litellm_params"]["api_key"]).trim();
    records
        .iter()
        .find(|key| !explicit.is_empty() && key.value == explicit)
        .or_else(|| records.first())
        .cloned()
}

fn bind_row_to_key(row: &mut Value, key: &ProviderKeyRecord) -> Result<()> {
    let info = row["model_info"]
        .as_object_mut()
        .context("invalid route metadata")?;
    info.insert(
        "x-young-router-provider-key-id".into(),
        key.id.clone().into(),
    );
    info.insert("api_key_name".into(), key.name.clone().into());
    info.remove("x-young-router-account-ref");
    if key.value.trim().is_empty() {
        row["litellm_params"]
            .as_object_mut()
            .context("invalid route parameters")?
            .remove("api_key");
    } else {
        row["litellm_params"]["api_key"] = key.value.clone().into();
    }
    Ok(())
}

fn bind_model_relay_key(doc: &mut Value, payload: &Value) -> Result<()> {
    let provider_id = provider_key_for_payload(doc, payload)?;
    let provider = doc["providers"][&provider_id].clone();
    let records = provider_key_records(&provider_id, &provider);
    let requested = payload["provider_key_id"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("The selected provider key is unavailable")?;
    ensure!(
        requested.len() <= 256 && !requested.contains(['\0', '\r', '\n']),
        "The selected provider key is unavailable"
    );
    let target = records
        .iter()
        .find(|key| key.id == requested)
        .context("The selected provider key is unavailable")?
        .clone();
    ensure!(
        target.source["kind"] == "relay",
        "The selected provider key is not linked to a relay"
    );
    let rows = doc["model_list"].as_array().context("missing route list")?;
    let index = payload_model_index(rows, &provider_id, payload)?;
    let current = selected_key_record(&rows[index], &records);
    if current.as_ref().is_none_or(|key| key.id != target.id) {
        forget_codex_persistent(&mut doc["model_list"][index]);
    }
    bind_row_to_key(&mut doc["model_list"][index], &target)?;
    rebuild_route_keys(doc);
    Ok(())
}

fn detach_model_relay_key(doc: &mut Value, payload: &Value) -> Result<()> {
    let provider_id = provider_key_for_payload(doc, payload)?;
    let mut provider = doc["providers"][&provider_id].clone();
    let records = provider_key_records(&provider_id, &provider);
    let rows = doc["model_list"].as_array().context("missing route list")?;
    let index = payload_model_index(rows, &provider_id, payload)?;
    let current = selected_key_record(&rows[index], &records)
        .context("The linked provider key is unavailable")?;
    let detached = if current.source["kind"] == "relay" {
        ensure!(
            !current.value.trim().is_empty(),
            "The linked provider key has no materialized credential"
        );
        let preferred = payload["api_key_name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}-independent", current.name));
        let preferred = api_key_name(&preferred)?;
        let name = unique_detached_key_name(&records, &preferred);
        let id = format!("provider-slot-{}", uuid::Uuid::new_v4().simple());
        append_independent_key(&mut provider, &name, &current.value, &id)?;
        sync_primary_provider_key(&mut provider);
        ProviderKeyRecord {
            id,
            name,
            value: current.value,
            source: json!({"kind":"independent"}),
        }
    } else {
        current
    };
    let row = &mut doc["model_list"][index];
    bind_row_to_key(row, &detached)?;
    let manual = row["model_info"]
        .get("effective_order")
        .or_else(|| row["model_info"].get("x-young-router-manual-order"))
        .or_else(|| row["model_info"].get("order"))
        .or_else(|| row["litellm_params"].get("order"))
        .and_then(order_value)
        .unwrap_or_else(|| json!(0));
    row["model_info"]["x-young-router-order-mode"] = json!("manual");
    row["model_info"]["x-young-router-manual-order"] = manual.clone();
    row["model_info"]["effective_order"] = manual.clone();
    row["model_info"]["order"] = manual.clone();
    row["model_info"]
        .as_object_mut()
        .context("invalid route metadata")?
        .remove("x-young-router-relay-catalog-mode");
    row["model_info"]
        .as_object_mut()
        .context("invalid route metadata")?
        .remove("x-young-router-relay-source-model");
    row["litellm_params"]["order"] = manual;
    doc["providers"][&provider_id] = provider;
    rebuild_route_keys(doc);
    Ok(())
}

fn relay_import_source(raw_source: &Value) -> Result<Value> {
    ensure!(raw_source.is_object(), "Relay import source is invalid");
    let source = raw_source
        .get("source")
        .filter(|value| value.is_object())
        .unwrap_or(raw_source);
    ensure!(
        source
            .get("kind")
            .is_none_or(|kind| kind.as_str() == Some("relay")),
        "Relay dependency source is invalid"
    );
    let metadata = |field: &str| -> Result<String> {
        let value = source
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .filter(|value| !value.contains(['\0', '\r', '\n']))
            .context("Relay dependency source is invalid")?;
        Ok(value.to_owned())
    };
    Ok(json!({
        "kind":"relay",
        "station_id":metadata("station_id")?,
        "account_id":metadata("account_id")?,
        "resource_id":metadata("resource_id")?,
    }))
}

fn relay_import_models(raw_source: &Value) -> Result<Vec<String>> {
    let raw_models = if let Some(models) = raw_source.get("source_models") {
        models
    } else if let Some(models) = raw_source.get("models") {
        models
    } else {
        return Ok(Vec::new());
    };
    let raw_models = raw_models
        .as_array()
        .context("Relay model catalog is invalid")?;
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw_model in raw_models {
        let value = match raw_model {
            Value::String(value) => Some(value.as_str()),
            Value::Object(object) => object
                .get("id")
                .or_else(|| object.get("name"))
                .or_else(|| object.get("model"))
                .and_then(Value::as_str),
            _ => None,
        };
        let model = value.map(str::trim).unwrap_or_default();
        ensure!(
            !model.is_empty() && model.len() <= 256 && !model.contains(['\0', '\r', '\n']),
            "Relay model catalog is invalid"
        );
        if seen.insert(model.to_owned()) {
            models.push(model.to_owned());
        }
    }
    Ok(models)
}

fn relay_import_provider_name(value: &str) -> Result<()> {
    let mut characters = value.chars();
    ensure!(
        characters
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric())
            && characters.clone().count() <= 159
            && characters.all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
            }),
        "Relay provider name is invalid"
    );
    Ok(())
}

fn write_provider_key_records(provider: &mut Value, records: &[ProviderKeyRecord]) -> Result<()> {
    provider["api_keys"] = records
        .iter()
        .map(|record| {
            json!({
                "id":record.id,
                "name":record.name,
                "value":record.value,
            })
        })
        .collect::<Vec<_>>()
        .into();
    provider["x-young-router-relay-keys"] = json!({
        "version":1,
        "slots":records
            .iter()
            .map(|record| json!({
                "id":record.id,
                "api_key_name":record.name,
                "source":record.source,
            }))
            .collect::<Vec<_>>(),
    });
    sync_primary_provider_key(provider);
    Ok(())
}

fn stage_relay_import(doc: &mut Value, payload: &Value) -> Result<Value> {
    let mode = scalar_string(payload.get("import_mode").unwrap_or(&json!("linked")))
        .trim()
        .to_ascii_lowercase();
    ensure!(
        matches!(mode.as_str(), "linked" | "independent"),
        "Relay import mode is invalid"
    );
    let sources = payload["sources"]
        .as_array()
        .filter(|sources| !sources.is_empty())
        .context("Select at least one relay API resource")?;
    let mut providers = doc["providers"]
        .as_object()
        .cloned()
        .context("Provider/model configuration is invalid")?;
    let mut rows = doc["model_list"]
        .as_array()
        .cloned()
        .context("Provider/model configuration is invalid")?;
    let mut used_deployment_ids: std::collections::HashSet<String> = rows
        .iter()
        .filter_map(|row| row["model_info"]["id"].as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect();
    let mut provider_key_count = 0usize;
    let mut model_count = 0usize;
    let mut updated_model_count = 0usize;
    let mut imported_groups = Vec::new();

    for raw_source in sources {
        ensure!(raw_source.is_object(), "Relay import source is invalid");
        let source = relay_import_source(raw_source)?;
        let station_id = text(&source["station_id"]).to_owned();
        let mut provider_name =
            scalar_string(raw_source.get("provider_name").unwrap_or(&Value::Null))
                .trim()
                .to_owned();
        let station_provider = providers
            .iter()
            .find(|(_, provider)| {
                provider
                    .pointer("/x-young-router-provider-source/station_id")
                    .or_else(|| provider.get("relay_station_id"))
                    .and_then(Value::as_str)
                    .is_some_and(|station| station.trim() == station_id)
            })
            .map(|(name, _)| name.trim().to_owned())
            .unwrap_or_default();
        let named_provider_exists = providers.iter().any(|(name, provider)| {
            name.trim() == provider_name
                || provider
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|named| named.trim() == provider_name)
        });
        let placeholder_name = format!("relay-{station_id}");
        let joins_station_provider = !station_provider.is_empty()
            && (provider_name.is_empty()
                || provider_name == station_provider
                || !named_provider_exists
                || provider_name == placeholder_name);
        if joins_station_provider {
            provider_name = station_provider;
        } else if provider_name.is_empty() {
            provider_name = placeholder_name;
        }
        if !joins_station_provider {
            relay_import_provider_name(&provider_name)?;
        }

        let provider_key = providers
            .iter()
            .find(|(name, provider)| {
                name.trim() == provider_name
                    || provider
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|named| named.trim() == provider_name)
            })
            .map(|(name, _)| name.clone());
        let api_base = scalar_string(raw_source.get("api_base").unwrap_or(&Value::Null))
            .trim()
            .to_owned();
        let (provider_key, mut provider) = if let Some(provider_key) = provider_key {
            let provider = providers
                .get(provider_key.as_str())
                .cloned()
                .context("Provider/model configuration is invalid")?;
            (provider_key, provider)
        } else {
            (
                provider_name.clone(),
                json!({
                    "enabled":true,
                    "api_base":api_base,
                    "api_key":"",
                    "api_keys":[],
                    "x-young-router-relay-keys":{"version":1,"slots":[]},
                    "x-young-router-provider-source":{"kind":"custom"},
                }),
            )
        };
        if !api_base.is_empty() {
            provider["api_base"] = api_base.into();
        }

        let mut records = provider_key_records(&provider_key, &provider);
        let existing_key = if mode == "linked" {
            records.iter().position(|record| {
                record.source["kind"] == "relay"
                    && text(&record.source["station_id"]).trim() == station_id
                    && text(&record.source["account_id"]).trim()
                        == text(&source["account_id"]).trim()
                    && text(&record.source["resource_id"]).trim()
                        == text(&source["resource_id"]).trim()
            })
        } else {
            None
        };
        let key_index = if let Some(index) = existing_key {
            if raw_source
                .get("api_key")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
            {
                records[index].value = text(&raw_source["api_key"]).to_owned();
            }
            index
        } else {
            let preferred = scalar_string(
                raw_source
                    .get("api_key_name")
                    .or_else(|| raw_source.get("name"))
                    .unwrap_or(&json!("relay-key")),
            )
            .trim()
            .to_owned();
            let base = if preferred.is_empty() {
                "relay-key"
            } else {
                preferred.as_str()
            };
            let mut key_name = base.to_owned();
            let mut suffix = 2usize;
            while records.iter().any(|record| record.name == key_name) {
                key_name = format!("{base}-{suffix}");
                suffix += 1;
            }
            let key_name = api_key_name(&key_name)?;
            let key_id = loop {
                let candidate = format!("provider-slot-{}", uuid::Uuid::new_v4().simple());
                if !records.iter().any(|record| record.id == candidate) {
                    break candidate;
                }
            };
            let value = raw_source
                .get("api_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let key_source = if mode == "linked" {
                source.clone()
            } else {
                json!({"kind":"independent"})
            };
            records.push(ProviderKeyRecord {
                id: key_id,
                name: key_name,
                value,
                source: key_source,
            });
            provider_key_count += 1;
            records.len() - 1
        };
        let key = records[key_index].clone();
        write_provider_key_records(&mut provider, &records)?;

        let order_mode = {
            let value = scalar_string(raw_source.get("order_mode").unwrap_or(&json!("manual")))
                .trim()
                .to_owned();
            if value.is_empty() {
                "manual".to_owned()
            } else {
                value
            }
        };
        ensure!(
            matches!(order_mode.as_str(), "manual" | "relay_multiplier"),
            "Order mode must be manual or relay_multiplier"
        );
        let manual_order = order_value(raw_source.get("manual_order").unwrap_or(&json!(0)))
            .context("Manual route order is invalid")?;
        let effective_order = if order_mode == "relay_multiplier" {
            match raw_source.get("multiplier") {
                Some(value) if !value.is_null() && !scalar_string(value).trim().is_empty() => {
                    Some(order_value(value).context("Route order is invalid")?)
                }
                _ => None,
            }
        } else {
            Some(manual_order.clone())
        };

        for source_model in relay_import_models(raw_source)? {
            let public_model = source_model.trim().to_lowercase();
            let existing = rows.iter().position(|row| {
                let info = &row["model_info"];
                text(&info["provider"]).trim() == provider_key
                    && text(&info["x-young-router-provider-key-id"]).trim() == key.id
                    && text(&row["litellm_params"]["model"]).trim()
                        == format!("openai/{source_model}")
                    && text(&row["model_name"]).trim() == public_model
            });
            if let Some(index) = existing {
                let previous_order = rows[index]["model_info"]
                    .get("order")
                    .or_else(|| rows[index]["litellm_params"].get("order"))
                    .filter(|value| !value.is_null() && !scalar_string(value).trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| manual_order.clone());
                let order = effective_order.clone().unwrap_or(previous_order);
                rows[index]["model_info"]["x-young-router-provider-key-id"] = key.id.clone().into();
                rows[index]["model_info"]["api_key_name"] = key.name.clone().into();
                rows[index]["model_info"]["x-young-router-order-mode"] = order_mode.clone().into();
                rows[index]["model_info"]["x-young-router-manual-order"] = manual_order.clone();
                rows[index]["model_info"]["effective_order"] =
                    effective_order.clone().unwrap_or(Value::Null);
                rows[index]["model_info"]["order"] = order.clone();
                rows[index]["litellm_params"]["order"] = order;
                bind_row_to_key(&mut rows[index], &key)?;
                updated_model_count += 1;
            } else {
                let deployment_id = loop {
                    let candidate = generated_id();
                    if used_deployment_ids.insert(candidate.clone()) {
                        break candidate;
                    }
                };
                let stored_order_mode = if mode == "linked" {
                    order_mode.as_str()
                } else {
                    "manual"
                };
                let order = if stored_order_mode == "manual" {
                    manual_order.clone()
                } else {
                    effective_order
                        .clone()
                        .unwrap_or_else(|| manual_order.clone())
                };
                let patch = json!({
                    "model_name":public_model,
                    "litellm_model":format!("openai/{source_model}"),
                    "api_base":"",
                    "api_key_name":key.name,
                    "provider_key_id":key.id,
                    "order_mode":stored_order_mode,
                    "manual_order":manual_order,
                    "order":order,
                    "enabled":true,
                    "model_enabled":true,
                    "upstream_url_surface":"openai/responses",
                });
                let mut row = json!({
                    "model_name":public_model,
                    "litellm_params":{},
                    "model_info":{"id":deployment_id,"provider":provider_key},
                });
                update_model(&mut row, &patch, &provider)?;
                normalize_new_model(&mut row, &patch, &provider)?;
                row["model_info"]["effective_order"] = if stored_order_mode == "manual" {
                    manual_order.clone()
                } else {
                    effective_order.clone().unwrap_or(Value::Null)
                };
                rows.push(row);
                imported_groups.push(public_model);
                model_count += 1;
            }
        }
        providers.insert(provider_key, provider);
    }

    doc["providers"] = Value::Object(providers);
    doc["model_list"] = rows.into();
    if let Some(groups) = doc
        .pointer_mut("/litellm_settings/public_model_groups")
        .and_then(Value::as_array_mut)
    {
        for name in imported_groups {
            if !groups.iter().any(|group| group == &name) {
                groups.push(name.into());
            }
        }
    }
    rebuild_route_keys(doc);
    Ok(json!({
        "operation":"relay_import",
        "import_mode":mode,
        "resource_count":sources.len(),
        "provider_key_count":provider_key_count,
        "model_count":model_count,
        "updated_model_count":updated_model_count,
    }))
}

pub fn dispatch(
    doc: &mut Value,
    action: &Value,
    pending_credential: Option<&str>,
) -> Result<Value> {
    dispatch_with_baseline(doc, action, pending_credential, None)
}

pub(crate) fn dispatch_with_baseline(
    doc: &mut Value,
    action: &Value,
    pending_credential: Option<&str>,
    baseline: Option<&str>,
) -> Result<Value> {
    let kind = text(&action["type"])
        .trim()
        .replace(['-', '.', '/'], "_")
        .to_ascii_lowercase();
    let p = &action["payload"];
    let mut operation_summary = Value::Null;
    let id = provider_id(p);
    ensure!(
        !(p.get("patch").is_some() && p.get("changes").is_some()),
        "ambiguous changes"
    );
    let patch = p.get("changes").or_else(|| p.get("patch")).unwrap_or(p);
    ensure!(patch.is_object(), "invalid patch");
    if matches!(kind.as_str(), "relay_import" | "providers_relay_import") {
        return stage_relay_import(doc, p);
    }
    let relay_source = || -> Result<Value> {
        let source = p
            .get("source")
            .filter(|value| value.is_object())
            .unwrap_or(p);
        let kind = source["kind"].as_str().unwrap_or("relay");
        ensure!(kind == "relay", "Relay source kind is invalid");
        let station_id = text(&source["station_id"]).trim();
        let account_id = text(&source["account_id"]).trim();
        let resource_id = text(&source["resource_id"]).trim();
        ensure!(
            !station_id.is_empty()
                && !account_id.is_empty()
                && !resource_id.is_empty()
                && !resource_id.starts_with("pending-"),
            "Relay API key material is unavailable"
        );
        Ok(json!({
            "kind": "relay",
            "station_id": station_id,
            "account_id": account_id,
            "resource_id": resource_id,
        }))
    };
    let endpoint_patch = match kind.as_str() {
        "provider_add" | "add_provider" => p
            .get("provider")
            .filter(|v| v.is_object())
            .unwrap_or(p)
            .get("api_base"),
        "provider_patch" | "patch_provider" => patch.get("api_base"),
        _ => None,
    };
    if let Some(endpoint) = endpoint_patch {
        let url = reqwest::Url::parse(text(endpoint))?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "invalid endpoint"
        );
    }
    let provider_for_patch = if matches!(kind.as_str(), "model_patch" | "patch_model") {
        if let Some(destination) = patch
            .get("destination_provider_id")
            .and_then(Value::as_str)
            .filter(|destination| !destination.is_empty())
        {
            destination
        } else if id.is_empty() {
            let requested = p["model_id"].as_str().context("missing model id")?;
            let (_, row) = doc["model_list"]
                .as_array()
                .context("missing routes")?
                .iter()
                .enumerate()
                .find(|(idx, r)| model_reference_matches(r, *idx, requested))
                .context("unknown route")?;
            text(&row["model_info"]["provider"])
        } else {
            id
        }
    } else {
        id
    };
    let key_provider = if matches!(
        kind.as_str(),
        "model_patch"
            | "patch_model"
            | "model_add"
            | "add_model"
            | "model_add_many"
            | "add_models"
            | "model_import_service_catalog"
            | "model_import_catalog"
    ) {
        doc["providers"][provider_for_patch].clone()
    } else {
        Value::Null
    };
    if kind == "model_select_relay_resource" {
        let resolved = p
            .get("source")
            .filter(|value| value.is_object())
            .unwrap_or(p);
        let station_id = text(&resolved["station_id"]).trim();
        let account_id = text(&resolved["account_id"]).trim();
        let resource_id = text(&resolved["resource_id"]).trim();
        ensure!(
            !id.is_empty()
                && !station_id.is_empty()
                && !account_id.is_empty()
                && !resource_id.is_empty(),
            "invalid relay resource"
        );
        let provider_root = doc["providers"]
            .get(id)
            .and_then(|provider| service_root(&provider["api_base"]));
        let relay_root = service_root(&resolved["api_base"]);
        ensure!(
            provider_root.is_some() && provider_root == relay_root,
            "Relay API key does not match the provider Base URL"
        );
        let provider = doc["providers"]
            .get_mut(id)
            .filter(|provider| provider.is_object())
            .context("unknown provider")?;
        if provider["api_keys"].is_null() {
            provider["api_keys"] = json!([]);
        }
        if provider["x-young-router-relay-keys"].is_null() {
            provider["x-young-router-relay-keys"] = json!({"version":1,"slots":[]});
        }
        let slots = provider["x-young-router-relay-keys"]["slots"]
            .as_array_mut()
            .context("invalid key slots")?;
        let existing = slots.iter().find(|slot| {
            slot["source"]["kind"] == "relay"
                && slot["source"]["station_id"] == station_id
                && slot["source"]["account_id"] == account_id
                && slot["source"]["resource_id"] == resource_id
        });
        let imported = existing.is_none();
        let (key_id, key_name) = if let Some(slot) = existing {
            (
                text(&slot["id"]).to_owned(),
                text(&slot["api_key_name"]).to_owned(),
            )
        } else {
            let key_id = format!("provider-slot-{}", generated_id());
            let key_name = {
                let requested = text(&p["api_key_name"]).trim();
                let preferred = (!requested.is_empty())
                    .then_some(requested)
                    .or_else(|| {
                        let name = text(&resolved["api_key_name"]).trim();
                        (!name.is_empty()).then_some(name)
                    })
                    .or_else(|| {
                        let name = text(&resolved["name"]).trim();
                        (!name.is_empty()).then_some(name)
                    })
                    .or_else(|| (!resource_id.is_empty()).then_some(resource_id))
                    .unwrap_or("relay-key");
                let mut name = preferred.to_owned();
                let mut suffix = 2usize;
                while slots
                    .iter()
                    .any(|slot| slot["api_key_name"].as_str() == Some(name.as_str()))
                {
                    name = format!("{preferred}-{suffix}");
                    suffix += 1;
                }
                name
            };
            slots.push(json!({
                "id": key_id,
                "api_key_name": key_name,
                "source": {
                    "kind": "relay",
                    "station_id": station_id,
                    "account_id": account_id,
                    "resource_id": resource_id,
                }
            }));
            (key_id, key_name)
        };
        let model_ref = p["model_id"].as_str().context("missing model id")?;
        let row = doc["model_list"]
            .as_array_mut()
            .context("missing route list")?
            .iter_mut()
            .enumerate()
            .find(|(index, row)| {
                model_reference_matches(row, *index, model_ref)
                    && row["model_info"]["provider"] == id
            })
            .map(|(_, row)| row)
            .context("unknown route")?;
        row["model_info"]["x-young-router-provider-key-id"] = key_id.clone().into();
        row["model_info"]["api_key_name"] = key_name.clone().into();
        row["model_info"]["x-young-router-account-ref"] = json!("");
        let summary = json!({
            "operation": "model_relay_key_selected",
            "provider_id": id,
            "slot_id": key_id,
            "api_key_name": key_name,
            "model_id": model_ref,
            "imported": imported,
            "reused": !imported,
            "source": {
                "kind": "relay",
                "station_id": station_id,
                "account_id": account_id,
                "resource_id": resource_id,
            }
        });
        rebuild_route_keys(doc);
        return Ok(summary);
    }
    if matches!(kind.as_str(), "set_raw" | "setraw" | "set" | "replace")
        && (matches!(kind.as_str(), "set_raw" | "setraw")
            || p.get("document").is_some()
            || ["config", "config_text", "raw_yaml", "text"]
                .iter()
                .any(|key| p.get(*key).is_some()))
    {
        replace_provider_document(doc, p)?;
        return Ok(Value::Null);
    }
    if matches!(kind.as_str(), "set" | "replace") {
        bail!("Provider/model raw configuration must be text");
    }
    if matches!(kind.as_str(), "provider_clear_key" | "clear_provider_key") {
        clear_provider_keys(doc, p)?;
        return Ok(Value::Null);
    }
    if matches!(kind.as_str(), "provider_move" | "move_provider") {
        move_provider(doc, p)?;
        return Ok(Value::Null);
    }
    if matches!(kind.as_str(), "model_move" | "move_model") {
        move_model(doc, p)?;
        return Ok(Value::Null);
    }
    if kind == "model_discard_added" {
        discard_added_models(doc, p, baseline)?;
        return Ok(Value::Null);
    }
    if matches!(
        kind.as_str(),
        "model_link_relay_key" | "model_rebind_relay_key"
    ) {
        bind_model_relay_key(doc, p)?;
        return Ok(Value::Null);
    }
    if kind == "model_detach_relay_key" {
        detach_model_relay_key(doc, p)?;
        return Ok(Value::Null);
    }
    if matches!(
        kind.as_str(),
        "relay_dependency_policy" | "relay_apply_dependency_policy"
    ) {
        let before_names: std::collections::BTreeSet<String> = doc["model_list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["model_name"].as_str().map(str::to_owned))
            .collect();
        let resources = p.get("resources").or_else(|| p.get("source")).unwrap_or(p);
        let policy = p["policy"]
            .as_str()
            .context("Relay dependency policy is invalid")?;
        let outcome = apply_relay_dependency_policy(doc, resources, policy, p.get("rebind"))?;
        ensure!(
            outcome["issues"].as_array().is_none_or(Vec::is_empty),
            "Relay dependency policy could not be applied"
        );
        let after_names: std::collections::BTreeSet<String> = doc["model_list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["model_name"].as_str().map(str::to_owned))
            .collect();
        for name in before_names.difference(&after_names) {
            update_public_references(doc, name, None)?;
        }
        return Ok(outcome);
    }
    let provider_snapshot = doc["providers"].clone();
    let rows = doc["model_list"].as_array_mut().unwrap();
    let before: std::collections::HashSet<String> = rows
        .iter()
        .filter_map(|r| r["model_name"].as_str().map(str::to_owned))
        .collect();
    match kind.as_str() {
        "public_model_patch"
        | "public_models_patch"
        | "public_model_delete"
        | "public_models_delete"
        | "delete_public_model" => {
            let deleting = matches!(
                kind.as_str(),
                "public_model_delete" | "public_models_delete" | "delete_public_model"
            );
            if !deleting {
                ensure!(
                    patch
                        .as_object()
                        .is_some_and(|changes| changes.keys().all(|key| matches!(
                            key.as_str(),
                            "name"
                                | "model_name"
                                | "public_model"
                                | "new_name"
                                | "max_input_tokens"
                        ))),
                    "unsupported public model change"
                );
            }
            let old = p["public_model"].as_str().unwrap_or(text(&p["model_name"]));
            ensure!(rows.iter().any(|r| r["model_name"] == old), "unknown model");
            if deleting {
                rows.retain(|r| r["model_name"] != old);
                update_public_references(doc, old, None)?;
            } else {
                let new = patch
                    .get("new_name")
                    .or_else(|| patch.get("name"))
                    .or_else(|| patch.get("model_name"))
                    .map(|n| {
                        n.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.contains(char::is_control))
                            .context("invalid public name")
                    })
                    .transpose()?
                    .filter(|name| *name != old);
                for row in rows.iter_mut().filter(|r| r["model_name"] == old) {
                    if let Some(name) = new {
                        row["model_name"] = name.into()
                    }
                    if let Some(w) = patch.get("max_input_tokens") {
                        let value = if w.is_null()
                            || w == false
                            || w.as_u64() == Some(0)
                            || w.as_str()
                                .is_some_and(|raw| raw.trim().is_empty() || raw.trim() == "0")
                        {
                            None
                        } else {
                            Some(positive_int(w).context("invalid public context window")?)
                        };
                        if let Some(value) = value {
                            row["model_info"]["max_input_tokens"] = Value::from(value);
                        } else {
                            row["model_info"]
                                .as_object_mut()
                                .map(|info| info.remove("max_input_tokens"));
                        }
                    }
                }
                update_public_references(doc, old, new)?;
            }
        }
        "model_add"
        | "add_model"
        | "model_add_many"
        | "add_models"
        | "model_import_service_catalog"
        | "model_import_catalog" => {
            let import_catalog = matches!(
                kind.as_str(),
                "model_import_service_catalog" | "model_import_catalog"
            );
            let add_many = matches!(kind.as_str(), "model_add_many" | "add_models");
            ensure!(provider_snapshot.get(id).is_some(), "unknown provider");
            let managed_ofm = matches!(
                key_provider["x-young-router-provider-auth"]["kind"].as_str(),
                Some(
                    "our_free_model_login"
                        | "our_free_model"
                        | "our-free-model"
                        | "our_free_model_kilo"
                        | "our-free-model-kilo"
                        | "kilo_login"
                )
            );
            let prepared_models = p
                .get("_young_router_prepared")
                .and_then(|prepared| prepared.get("models"))
                .and_then(Value::as_array)
                .cloned();
            let models = if import_catalog && let Some(models) = prepared_models {
                models
            } else if add_many || import_catalog {
                p["models"].as_array().context("missing models")?.clone()
            } else {
                vec![p.get("model").unwrap_or(patch).clone()]
            };
            let mut existing_upstreams: std::collections::BTreeSet<String> = rows
                .iter()
                .filter(|row| row["model_info"]["provider"] == id)
                .filter_map(|row| {
                    let model = row["litellm_params"]["model"].as_str()?;
                    Some(display_upstream_model(model).to_owned())
                })
                .collect();
            let mut added_rows = Vec::new();
            for (index, mut item) in models.into_iter().enumerate() {
                let prepared_index = item
                    .get("_young_router_prepared_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(index as u64);
                let requested_upstream = item
                    .get("upstream_model")
                    .or_else(|| item.get("litellm_model"))
                    .or_else(|| item.get("model"))
                    .or_else(|| item.get("name"))
                    .or_else(|| item.get("model_name"))
                    .and_then(Value::as_str)
                    .map(display_upstream_model)
                    .unwrap_or_default()
                    .to_owned();
                if managed_ofm
                    && (add_many || import_catalog)
                    && !requested_upstream.is_empty()
                    && existing_upstreams.contains(&requested_upstream)
                {
                    continue;
                }
                if item["imported"] == true {
                    let public_name = item["model_name"]
                        .as_str()
                        .or_else(|| item["name"].as_str())
                        .or_else(|| item["public_model"].as_str())
                        .context("missing name")?
                        .trim();
                    let preserve = item["imported_name_case"]
                        .as_str()
                        .is_some_and(|case| case.trim().eq_ignore_ascii_case("original"));
                    let public_name = if preserve {
                        public_name.to_owned()
                    } else {
                        public_name.to_lowercase()
                    };
                    item["model_name"] = public_name.into();
                    if managed_ofm && let Some(item) = item.as_object_mut() {
                        item.remove("max_input_tokens");
                    }
                }
                if normalize_new_model_capabilities(&mut item).is_err() {
                    bail!("invalid service provider model info");
                }
                if let Some(item) = item.as_object_mut() {
                    item.remove("_young_router_prepared_index");
                }
                apply_account_route_defaults(&id, &key_provider, &mut item);
                let mut row =
                    json!({"model_info":{"id":generated_id(),"provider":id},"litellm_params":{}});
                update_model(&mut row, &item, &key_provider)?;
                normalize_new_model(&mut row, &item, &key_provider)?;
                let upstream = display_upstream_model(text(&row["litellm_params"]["model"]));
                if managed_ofm && !upstream.is_empty() {
                    existing_upstreams.insert(upstream.to_owned());
                }
                added_rows.push(json!({
                    "index": prepared_index,
                    "id": row["model_info"]["id"],
                }));
                doc["model_list"].as_array_mut().unwrap().push(row);
            }
            if add_many {
                operation_summary = json!({
                    "operation": "model_add_many",
                    "added_rows": added_rows,
                });
            } else if import_catalog {
                operation_summary = json!({
                    "operation": "model_import_service_catalog",
                    "provider_id": id,
                    "auth_kind": if managed_ofm {
                        crate::our_free_model::AUTH_KIND
                    } else {
                        key_provider["x-young-router-provider-auth"]["kind"]
                            .as_str()
                            .unwrap_or("api_key")
                    },
                    "imported": added_rows.len(),
                    "added_rows": added_rows,
                });
            }
        }
        "model_patch"
        | "patch_model"
        | "model_delete"
        | "delete_model"
        | "model_duplicate"
        | "model_move_provider" => {
            let index = rows
                .iter()
                .enumerate()
                .position(|(i, r)| {
                    p["model_id"]
                        .as_str()
                        .is_some_and(|requested| model_reference_matches(r, i, requested))
                        && (id.is_empty() || r["model_info"]["provider"] == id)
                })
                .context("unknown route")?;
            if matches!(kind.as_str(), "model_delete" | "delete_model") {
                rows.remove(index);
            } else if kind == "model_move_provider" {
                let destination = text(&p["destination_provider_id"]);
                let destination_provider = provider_snapshot
                    .get(destination)
                    .filter(|provider| provider.is_object())
                    .context("unknown destination provider")?;
                if destination != id {
                    let source_key_name =
                        text(&rows[index]["model_info"]["api_key_name"]).to_owned();
                    let destination_keys = provider_key_records(destination, destination_provider);
                    let chosen = (!source_key_name.is_empty())
                        .then(|| {
                            destination_keys
                                .iter()
                                .find(|key| key.name == source_key_name)
                        })
                        .flatten()
                        .or_else(|| destination_keys.first())
                        .cloned();
                    let mut moved = rows.remove(index);
                    forget_codex_persistent(&mut moved);
                    let manual = moved["model_info"]
                        .get("effective_order")
                        .or_else(|| moved["model_info"].get("x-young-router-manual-order"))
                        .or_else(|| moved["model_info"].get("order"))
                        .or_else(|| moved["litellm_params"].get("order"))
                        .and_then(order_value)
                        .unwrap_or_else(|| json!(0));
                    moved["model_info"]["provider"] = json!(destination);
                    moved["litellm_params"]
                        .as_object_mut()
                        .context("invalid route parameters")?
                        .remove("api_base");
                    moved["model_info"]
                        .as_object_mut()
                        .context("invalid route metadata")?
                        .remove("api_key_name");
                    moved["model_info"]
                        .as_object_mut()
                        .context("invalid route metadata")?
                        .remove("x-young-router-provider-key-id");
                    moved["model_info"]
                        .as_object_mut()
                        .context("invalid route metadata")?
                        .remove("x-young-router-account-ref");
                    moved["litellm_params"]
                        .as_object_mut()
                        .context("invalid route parameters")?
                        .remove("api_key");
                    moved["model_info"]["x-young-router-order-mode"] = json!("manual");
                    moved["model_info"]["x-young-router-manual-order"] = manual.clone();
                    moved["model_info"]["effective_order"] = manual.clone();
                    moved["model_info"]["order"] = manual.clone();
                    moved["litellm_params"]["order"] = manual;
                    moved["model_info"]
                        .as_object_mut()
                        .context("invalid route metadata")?
                        .remove("x-young-router-relay-catalog-mode");
                    moved["model_info"]
                        .as_object_mut()
                        .context("invalid route metadata")?
                        .remove("x-young-router-relay-source-model");
                    if let Some(key) = chosen {
                        bind_row_to_key(&mut moved, &key)?;
                    }
                    normalize_model_account(&mut moved, destination_provider)?;
                    rows.push(moved);
                }
            } else if kind == "model_duplicate" {
                let mut r = rows[index].clone();
                r["model_info"]["id"] = json!(generated_id());
                rows.push(r)
            } else {
                if let Some(destination) = patch
                    .get("destination_provider_id")
                    .and_then(Value::as_str)
                    .filter(|destination| !destination.is_empty())
                {
                    let source = &rows[index]["model_info"]["provider"];
                    if source != destination {
                        let target_provider = provider_snapshot
                            .get(destination)
                            .filter(|provider| provider.is_object())
                            .context("unknown destination provider")?;
                        rows[index]["model_info"]["provider"] = json!(destination);
                        rows[index]["litellm_params"]["api_base"] =
                            target_provider["api_base"].clone();
                        rows[index]["litellm_params"]
                            .as_object_mut()
                            .context("invalid route parameters")?
                            .remove("api_key");
                        rows[index]["model_info"]
                            .as_object_mut()
                            .context("invalid route metadata")?
                            .remove("api_key_name");
                        rows[index]["model_info"]
                            .as_object_mut()
                            .context("invalid route metadata")?
                            .remove("x-young-router-provider-key-id");
                    }
                }
                update_model(&mut rows[index], patch, &key_provider)?
            }
        }
        "model_delete_many" | "delete_models" => {
            let selected = p["model_ids"]
                .as_array()
                .context("missing model ids")?
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()
                .context("invalid model ids")?;
            ensure!(
                !selected.is_empty()
                    && selected.len() <= 4096
                    && selected.iter().all(|value| !value.is_empty()),
                "invalid model ids"
            );
            let selected: std::collections::HashSet<&str> = selected.into_iter().collect();
            let mut index = 0usize;
            let mut deleted = 0usize;
            rows.retain(|row| {
                let remove = row["model_info"]["provider"] == id
                    && selected
                        .iter()
                        .any(|requested| model_reference_matches(row, index, requested));
                index += 1;
                if remove {
                    deleted += 1;
                }
                !remove
            });
            ensure!(deleted > 0, "unknown route");
        }
        "routes_reorder_group" | "route_reorder_group" => {
            let public_model = text(&p["public_model"]);
            ensure!(!public_model.is_empty(), "missing public model");
            let route_ids = p["route_ids"]
                .as_array()
                .context("missing route order")?
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()
                .context("invalid route order")?;
            ensure!(
                !route_ids.is_empty() && route_ids.len() <= 4096,
                "invalid route order"
            );
            let unique: std::collections::HashSet<_> = route_ids.iter().copied().collect();
            ensure!(unique.len() == route_ids.len(), "duplicate route order");
            for (order, id) in route_ids.iter().enumerate() {
                let (index, row) = rows
                    .iter()
                    .enumerate()
                    .find(|(index, row)| model_reference_matches(row, *index, id))
                    .context("unknown route")?;
                ensure!(
                    row["model_name"] == public_model,
                    "route belongs to another public model"
                );
                rows[index]["model_info"]["order"] = json!(order);
                rows[index]["model_info"]["x-young-router-order-mode"] = json!("manual");
                rows[index]["model_info"]["x-young-router-manual-order"] = json!(order);
                rows[index]["litellm_params"]["order"] = json!(order);
            }
        }
        "provider_key_patch" | "provider_key_add" | "provider_key_delete" => {
            let new = text(&p["name"]);
            ensure!(
                !new.is_empty() && new.chars().count() <= 160 && !new.contains(char::is_control),
                "invalid key name"
            );
            let mut owned = doc["providers"]
                .get(id)
                .filter(|p| p.is_object())
                .context("unknown provider")?
                .clone();
            let provider = &mut owned;
            ensure!(
                provider["x-young-router-provider-auth"]["kind"]
                    .as_str()
                    .is_none_or(|k| k == "api_key"),
                "account-managed provider"
            );
            ensure!(
                p.get("value").is_none() && p.get("api_key").is_none(),
                "use a secret capability"
            );
            if provider["api_keys"].is_null() {
                provider["api_keys"] = json!([]);
            }
            if provider["x-young-router-relay-keys"].is_null() {
                provider["x-young-router-relay-keys"] = json!({"version":1,"slots":[]});
            }
            let mut slots = provider["x-young-router-relay-keys"]["slots"]
                .as_array()
                .context("invalid key slots")?
                .clone();
            let keys = provider["api_keys"]
                .as_array_mut()
                .context("invalid provider keys")?;
            let old = if kind == "provider_key_patch" {
                text(&p["old_name"])
            } else {
                new
            };
            let entry = keys.iter().position(|k| k["name"] == old);
            let slot = slots.iter().position(|s| s["api_key_name"] == old);
            if kind == "provider_key_add" {
                ensure!(entry.is_none() && slot.is_none(), "duplicate key name");
                slots.push(json!({"api_key_name":new,"id":uuid::Uuid::new_v4().simple().to_string(),"source":{"kind":"independent"}}));
            } else {
                ensure!(
                    !old.is_empty() && (entry.is_some() || slot.is_some()),
                    "unknown key"
                );
                let key_id = slot
                    .and_then(|i| slots[i]["id"].as_str())
                    .or_else(|| entry.and_then(|i| keys[i]["id"].as_str()))
                    .map(str::to_owned);
                let bound = |row: &Value| {
                    let info = &row["model_info"];
                    info["provider"] == id
                        && match info["x-young-router-provider-key-id"]
                            .as_str()
                            .filter(|v| !v.is_empty())
                        {
                            Some(v) => key_id.as_deref() == Some(v),
                            None => info["api_key_name"] == old,
                        }
                };
                if kind == "provider_key_delete" {
                    if let Some(i) = entry {
                        keys.remove(i);
                    }
                    if let Some(i) = slot {
                        slots.remove(i);
                    }
                    doc["model_list"]
                        .as_array_mut()
                        .context("missing model list")?
                        .retain(|r| !bound(r));
                } else {
                    ensure!(
                        slot.is_none_or(|i| slots[i]["source"]["kind"] != "relay"),
                        "station-managed key"
                    );
                    ensure!(
                        new == old
                            || (!keys.iter().any(|k| k["name"] == new)
                                && !slots.iter().any(|s| s["api_key_name"] == new)),
                        "duplicate key name"
                    );
                    if let Some(i) = entry {
                        keys[i]["name"] = new.into()
                    }
                    if let Some(i) = slot {
                        slots[i]["api_key_name"] = new.into()
                    }
                    for row in doc["model_list"]
                        .as_array_mut()
                        .context("missing model list")?
                        .iter_mut()
                        .filter(|r| bound(r))
                    {
                        row["model_info"]["api_key_name"] = new.into()
                    }
                }
            }
            provider["x-young-router-relay-keys"]["slots"] = slots.into();
            doc["providers"][id] = owned;
        }
        "service_provider_add" | "service_add_provider" => {
            let requested = text(&p["name"]).trim();
            let kind = if p.get("auth_kind").is_some_and(Value::is_string) {
                text(&p["auth_kind"])
            } else {
                text(&p["kind"])
            }
            .trim()
            .to_ascii_lowercase();
            let legacy_kilo = matches!(
                kind.as_str(),
                "our_free_model_kilo" | "our-free-model-kilo" | "kilo_login"
            );
            let managed_ofm = legacy_kilo
                || matches!(
                    kind.as_str(),
                    "our_free_model_login" | "our_free_model" | "our-free-model"
                );
            let channel = match p.get("channel") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(value)) => value.trim().to_ascii_lowercase(),
                Some(_) => bail!("The requested Our Free Model channel is unavailable"),
            };
            if managed_ofm
                && (channel.len() > 32
                    || !channel.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
                    }))
            {
                bail!("The requested Our Free Model channel is unavailable");
            }
            let ofm_channel = if legacy_kilo {
                if !channel.is_empty() && channel != "kilo" {
                    bail!("The requested Our Free Model channel is unavailable");
                }
                "kilo".to_owned()
            } else {
                channel.clone()
            };
            let ofm_provider = if managed_ofm {
                Some(
                    crate::our_free_model::provider_for_channel(&ofm_channel).ok_or_else(|| {
                        anyhow::anyhow!("The requested Our Free Model channel is unavailable")
                    })?,
                )
            } else {
                None
            };
            let (default_name, api_base, key_name, key_value, auth_kind, account) =
                if let Some(provider) = ofm_provider {
                    (
                        crate::our_free_model::display_name(provider),
                        crate::our_free_model::api_base_env(provider),
                        crate::our_free_model::API_KEY_NAME,
                        crate::our_free_model::api_key_env(provider),
                        crate::our_free_model::AUTH_KIND,
                        None,
                    )
                } else {
                    match kind.as_str() {
                        "openai_login" => (
                            "ChatGPT",
                            "https://api.openai.com/v1",
                            "",
                            "",
                            "openai_login",
                            Some(("account-1", "ChatGPT")),
                        ),
                        "workbuddy_login" | "workbuddy" => (
                            "WorkBuddy",
                            "os.environ/YOUNG_ROUTER_WORKBUDDY_BASE",
                            "workbuddy-local",
                            "os.environ/YOUNG_ROUTER_WORKBUDDY_KEY",
                            "workbuddy_login",
                            Some(("workbuddy", "WorkBuddy")),
                        ),
                        "workbuddy_global_login" | "workbuddy-global" => (
                            "WorkBuddy Global",
                            "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE",
                            "workbuddy-local",
                            "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY",
                            "workbuddy_global_login",
                            Some(("workbuddy-global", "WorkBuddy Global")),
                        ),
                        _ => bail!("unsupported service provider"),
                    }
                };
            let name = if requested.is_empty() {
                default_name.to_owned()
            } else {
                requested.to_owned()
            };
            let stored_auth_kind = auth_kind;
            ensure!(
                !name.is_empty() && !name.contains(char::is_control),
                "invalid name"
            );
            let providers = doc["providers"]
                .as_object_mut()
                .context("missing providers")?;
            ensure!(
                !providers.contains_key(&name),
                "A provider with this name already exists"
            );
            let mut entry = json!({
                "enabled": true,
                "api_base": api_base,
                "api_keys": [],
                "x-young-router-provider-auth": {"kind": stored_auth_kind, "credential_ref": account.map_or("", |a| a.0)},
            });
            if !key_name.is_empty() {
                let key_id = generated_id();
                entry["api_keys"] = json!([{"name":key_name,"value":key_value}]);
                entry["x-young-router-relay-keys"] = json!({
                    "version":1,
                    "slots":[{"api_key_name":key_name,"id":key_id,"source":{"kind":"independent"}}]
                });
            }
            if managed_ofm {
                entry["x-young-router-provider-auth"] = json!({
                    "kind":stored_auth_kind,
                    "credential_ref":format!("provider-auth-{}", uuid::Uuid::new_v4().simple())
                });
                if !ofm_channel.is_empty() {
                    entry["x-young-router-provider-channel"] = json!(ofm_channel);
                }
            }
            if let Some((reference, label)) = account {
                entry["auth_accounts"] = json!([{"ref":reference,"label":label,"enabled":true}]);
            }
            entry["enabled"] = (p["enabled"] != false).into();
            providers.insert(name.clone(), entry.clone());
            let managed_workbuddy = matches!(
                stored_auth_kind,
                "workbuddy_login" | "workbuddy_global_login"
            );
            let prepared = p.get("_young_router_prepared");
            let raw_models = if let Some(models) = prepared
                .and_then(|prepared| prepared.get("models"))
                .and_then(Value::as_array)
            {
                models.clone()
            } else if let Some(models) = p.get("models").and_then(Value::as_array) {
                models.clone()
            } else if let Some(model) = p.get("model").filter(|model| model.is_object()) {
                vec![model.clone()]
            } else if managed_workbuddy {
                bail!("The WorkBuddy model list is unavailable");
            } else if managed_ofm {
                bail!("The Our Free Model model list is unavailable");
            } else {
                Vec::new()
            };
            for mut item in raw_models {
                ensure!(item.is_object(), "Service provider models must be objects");
                for field in [
                    "api_key",
                    "api_keys",
                    "token",
                    "access_token",
                    "credential",
                    "credential_ref",
                ] {
                    ensure!(
                        !item.get(field).is_some(),
                        "Service provider model credentials must use native secure input"
                    );
                }
                apply_account_route_defaults(&name, &entry, &mut item);
                let mut row = json!({
                    "model_info":{"id":generated_id(),"provider":name},
                    "litellm_params":{}
                });
                update_model(&mut row, &item, &entry)?;
                normalize_new_model(&mut row, &item, &entry)?;
                doc["model_list"]
                    .as_array_mut()
                    .context("missing model list")?
                    .push(row);
            }
            let auth_status = prepared
                .and_then(|prepared| prepared["auth_status"].as_str())
                .unwrap_or(if managed_ofm {
                    "signed_in"
                } else {
                    "signed_out"
                });
            operation_summary = json!({
                "operation": "service_provider_add",
                "provider_id": name,
                "editor_id": name,
                "auth_kind": stored_auth_kind,
                "auth_status": auth_status,
            });
        }
        "provider_import_relay_key" => {
            let source = relay_source()?;
            let provider = doc["providers"]
                .get_mut(id)
                .filter(|provider| provider.is_object())
                .context("unknown provider")?;
            if provider["api_keys"].is_null() {
                provider["api_keys"] = json!([]);
            }
            if provider["x-young-router-relay-keys"].is_null() {
                provider["x-young-router-relay-keys"] = json!({"version":1,"slots":[]});
            }
            let slots = provider["x-young-router-relay-keys"]["slots"]
                .as_array_mut()
                .context("invalid key slots")?;
            let existing = slots.iter().find(|slot| slot["source"] == source).cloned();
            let imported = existing.is_none();
            let slot = if let Some(slot) = existing {
                slot
            } else {
                let preferred = text(&p["api_key_name"]).trim();
                let base = if preferred.is_empty() {
                    text(&source["resource_id"]).trim()
                } else {
                    preferred
                };
                let base = if base.is_empty() { "relay-key" } else { base };
                let mut name = base.to_owned();
                let mut suffix = 2usize;
                while slots
                    .iter()
                    .any(|slot| slot["api_key_name"].as_str() == Some(name.as_str()))
                {
                    name = format!("{base}-{suffix}");
                    suffix += 1;
                }
                let id = format!("provider-slot-{}", generated_id());
                let slot = json!({
                    "id": id,
                    "api_key_name": name,
                    "source": source,
                });
                slots.push(slot.clone());
                slot
            };
            operation_summary = json!({
                "operation": "provider_relay_key_import",
                "provider_id": id,
                "slot_id": slot["id"],
                "api_key_name": slot["api_key_name"],
                "imported": imported,
                "reused": !imported,
                "source": source,
            });
        }
        "provider_select_relay_station" => {
            let source = p
                .get("source")
                .filter(|value| value.is_object())
                .context("Relay station is unavailable")?;
            let station_id = text(&source["station_id"]).trim();
            let station_name = text(&source["name"]).trim();
            let station_url = reqwest::Url::parse(text(&source["api_base"]))?;
            ensure!(
                matches!(station_url.scheme(), "http" | "https")
                    && station_url.host().is_some()
                    && station_url.username().is_empty()
                    && station_url.password().is_none()
                    && station_url.query().is_none()
                    && station_url.fragment().is_none(),
                "Relay station is unavailable"
            );
            let station_text = station_url.as_str().trim_end_matches('/');
            let station_origin = station_text
                .strip_suffix("/v1")
                .unwrap_or(station_text)
                .to_owned();
            ensure!(
                !station_id.is_empty() && !station_name.is_empty() && !station_origin.is_empty(),
                "Relay station is unavailable"
            );
            let providers = doc["providers"].as_object().context("missing providers")?;
            let original = providers.get(id).context("unknown provider")?.clone();
            ensure!(
                station_name == id || !providers.contains_key(station_name),
                "A provider with this name already exists"
            );
            let current_base = text(&original["api_base"]).trim().to_owned();
            let current_url = reqwest::Url::parse(&current_base).ok();
            let station_url = reqwest::Url::parse(&station_origin).ok();
            let site = |url: &reqwest::Url| {
                (
                    url.scheme().to_ascii_lowercase(),
                    url.host_str()
                        .unwrap_or_default()
                        .trim_start_matches("www.")
                        .to_ascii_lowercase(),
                    url.port_or_known_default(),
                )
            };
            let same_site = current_url
                .as_ref()
                .zip(station_url.as_ref())
                .is_some_and(|(current, station)| site(current) == site(station));
            let keep_v1 = current_url.as_ref().is_some_and(|url| {
                url.path()
                    .trim_end_matches('/')
                    .to_ascii_lowercase()
                    .ends_with("/v1")
            });
            let next_base = if same_site && keep_v1 {
                format!("{station_origin}/v1")
            } else {
                station_origin
            };
            if original["x-young-router-provider-source"]["kind"] == "relay"
                && original["x-young-router-provider-source"]["station_id"] == station_id
                && original["api_base"] == next_base
                && original["name"].as_str() == Some(station_name)
            {
                return Ok(Value::Null);
            }
            let mut provider = original;
            provider["api_base"] = next_base.clone().into();
            provider["x-young-router-provider-source"] = json!({
                "kind": "relay",
                "station_id": station_id,
            });
            let providers = doc["providers"]
                .as_object_mut()
                .context("missing providers")?;
            providers.remove(id);
            providers.insert(station_name.to_owned(), provider);
            for row in doc["model_list"]
                .as_array_mut()
                .context("missing model list")?
                .iter_mut()
                .filter(|row| row["model_info"]["provider"] == id)
            {
                row["model_info"]["provider"] = station_name.into();
                row["litellm_params"]["api_base"] = next_base.clone().into();
            }
            operation_summary = json!({
                "operation": "provider_relay_station_select",
                "provider_id": station_name,
                "station_id": station_id,
            });
        }
        "provider_add" | "add_provider" => {
            let entry = p
                .get("provider")
                .filter(|value| value.is_object())
                .unwrap_or(p);
            let name = text(&entry["name"]).trim();
            ensure!(!name.is_empty(), "invalid name");
            let requested_auth_kind = entry["auth_kind"]
                .as_str()
                .or_else(|| entry["x-young-router-provider-auth"]["kind"].as_str())
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .unwrap_or("api_key");
            ensure!(
                requested_auth_kind == "api_key",
                "Account login is managed in Service Provider Management"
            );
            ensure!(
                entry["x-young-router-provider-source"]["kind"]
                    .as_str()
                    .is_none_or(|kind| kind == "custom"),
                "Select a relay station to create a relay provider"
            );
            let requested_key_name = entry["initial_api_key_name"].as_str().unwrap_or("");
            let initial_key_name = api_key_name(if requested_key_name.trim().is_empty() {
                "default"
            } else {
                requested_key_name
            })?;
            if let Some(existing) = doc["providers"]
                .get(name)
                .filter(|value| value.is_object())
                .cloned()
            {
                let endpoint = crate::wire::endpoint_for(text(&entry["api_base"]), "models");
                let existing_endpoint =
                    crate::wire::endpoint_for(text(&existing["api_base"]), "models");
                ensure!(
                    p["reuse_same_provider"] == true
                        && !text(&entry["api_base"]).trim().is_empty()
                        && endpoint == existing_endpoint
                        && existing["x-young-router-provider-auth"]["kind"]
                            .as_str()
                            .is_none_or(|kind| kind == "api_key"),
                    "A provider with this name already exists"
                );
                let mut reused = existing;
                if let Some(credential) = pending_credential {
                    add_pending_key(&mut reused, &initial_key_name, credential)?;
                }
                doc["providers"][name] = reused;
            } else {
                let prepared = new_provider_keys(entry, pending_credential, &initial_key_name)?;
                let mut created = json!({
                    "enabled": entry["enabled"] != false,
                    "api_keys": prepared["api_keys"],
                    "x-young-router-relay-keys": {
                        "version": 1,
                        "slots": prepared["slots"],
                    },
                    "x-young-router-provider-source": {"kind":"custom"},
                });
                if let Some(api_base) = entry.get("api_base") {
                    created["api_base"] = api_base.clone();
                }
                doc["providers"][name] = created;
            }
            operation_summary = json!({
                "operation": "provider_add",
                "provider_id": name,
            });
        }
        "provider_delete"
        | "delete_provider"
        | "service_provider_delete"
        | "service_delete_provider" => {
            let service_delete = matches!(
                kind.as_str(),
                "service_provider_delete" | "service_delete_provider"
            );
            let current_auth_kind = provider_snapshot[id]["x-young-router-provider-auth"]["kind"]
                .as_str()
                .unwrap_or("api_key");
            ensure!(
                service_delete || current_auth_kind == "api_key",
                "Login providers are managed in Service Provider Management"
            );
            rows.retain(|r| r["model_info"]["provider"] != id);
            let removed = doc["providers"]
                .as_object_mut()
                .context("missing providers")?
                .remove(id)
                .context("unknown provider")?;
            operation_summary = json!({
                "operation": kind,
                "provider_id": id,
                "auth_kind": removed["x-young-router-provider-auth"]["kind"]
                    .as_str()
                    .unwrap_or("api_key"),
            });
        }
        "provider_patch"
        | "patch_provider"
        | "service_provider_patch"
        | "service_patch_provider" => {
            let service_patch = matches!(
                kind.as_str(),
                "service_provider_patch" | "service_patch_provider"
            );
            let changes = if service_patch {
                p.get("provider")
                    .filter(|value| value.is_object())
                    .or_else(|| p.get("changes").filter(|value| value.is_object()))
                    .or_else(|| p.get("patch").filter(|value| value.is_object()))
                    .unwrap_or(p)
            } else {
                patch
            };
            if service_patch {
                ensure!(
                    changes
                        .as_object()
                        .is_some_and(|fields| fields.keys().all(|key| matches!(
                            key.as_str(),
                            "name" | "enabled" | "auth_kind" | "kind"
                        ))),
                    "Only the service provider name and enabled state are editable"
                );
            }
            let providers = doc["providers"]
                .as_object_mut()
                .context("missing providers")?;
            let name = changes["name"].as_str().unwrap_or(id).trim();
            ensure!(
                !name.is_empty() && (name == id || !providers.contains_key(name)),
                "invalid name"
            );
            let mut v = providers.remove(id).context("unknown provider")?;
            let current_auth = v["x-young-router-provider-auth"]["kind"]
                .as_str()
                .unwrap_or("api_key")
                .to_owned();
            if service_patch
                && changes
                    .get("auth_kind")
                    .or_else(|| changes.get("kind"))
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind != current_auth.as_str())
            {
                bail!("A provider's type is fixed; create a provider of the new type");
            }
            ensure!(
                v["x-young-router-provider-source"]["kind"] != "relay"
                    || changes
                        .get("api_base")
                        .is_none_or(|base| base == &v["api_base"]),
                "A relay provider endpoint is set by its station"
            );
            for k in if service_patch {
                &["enabled"][..]
            } else {
                &["enabled", "api_base"][..]
            } {
                if let Some(x) = changes.get(k) {
                    v[k] = x.clone()
                }
            }
            if matches!(kind.as_str(), "provider_patch" | "patch_provider")
                && changes["provider_type"] == "custom"
            {
                v["x-young-router-provider-source"] = json!({"kind": "custom"});
            }
            providers.insert(name.to_owned(), v);
            for r in doc["model_list"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .filter(|r| r["model_info"]["provider"] == id)
            {
                r["model_info"]["provider"] = json!(name);
                if let Some(base) = changes.get("api_base") {
                    r["litellm_params"]["api_base"] = base.clone()
                }
            }
            if service_patch {
                operation_summary = json!({
                    "operation": "service_provider_patch",
                    "provider_id": name,
                    "auth_kind": current_auth,
                });
            }
        }
        _ => bail!("unsupported action"),
    }
    if matches!(
        kind.as_str(),
        "model_delete"
            | "delete_model"
            | "model_delete_many"
            | "provider_delete"
            | "delete_provider"
            | "service_provider_delete"
            | "service_delete_provider"
            | "provider_key_delete"
            | "model_patch"
            | "patch_model"
            | "model_move_provider"
            | "routes_reorder_group"
            | "model_add"
            | "add_model"
            | "model_add_many"
            | "add_models"
            | "model_import_service_catalog"
            | "model_import_catalog"
            | "service_provider_add"
    ) {
        let after: std::collections::BTreeSet<String> = doc["model_list"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["model_name"].as_str().map(str::to_owned))
            .collect();
        for name in before.iter().filter(|name| !after.contains(*name)) {
            update_public_references(doc, name, None)?;
        }
        if let Some(groups) = doc
            .pointer_mut("/litellm_settings/public_model_groups")
            .and_then(Value::as_array_mut)
        {
            for name in after {
                if !before.contains(&name) && !groups.iter().any(|v| v == &name) {
                    groups.push(name.into());
                }
            }
        }
    }
    rebuild_route_keys(doc);
    Ok(operation_summary)
}

#[cfg(test)]
mod endpoint_tests {
    use super::{
        apply_relay_dependency_policy, detach_relay_resource, endpoint, sync_relay_station_origin,
    };
    use serde_json::json;

    #[test]
    fn provider_inspector_shows_api_origin_without_openai_version_suffix() {
        assert_eq!(
            endpoint(&json!("https://888api.xin/v1")),
            "https://888api.xin"
        );
        assert_eq!(
            endpoint(&json!("https://api.example/v1/chat/completions")),
            "https://api.example/v1/chat/completions"
        );
    }

    #[test]
    fn deleting_a_relay_resource_disables_and_detaches_only_its_bound_routes() {
        let mut doc = serde_yaml::from_str::<serde_json::Value>(
            r#"
providers:
  relay:
    api_keys: []
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: slot-a
          api_key_name: Alpha
          source: {kind: relay, station_id: station-a, account_id: account-a, resource_id: resource-a}
        - id: slot-b
          api_key_name: Beta
          source: {kind: relay, station_id: station-a, account_id: account-a, resource_id: resource-b}
model_list:
  - model_name: alpha-route
    litellm_params: {model: upstream-a, api_key: stale-placeholder}
    model_info: {id: route-a, provider: relay, x-young-router-provider-key-id: slot-a, api_key_name: Alpha}
  - model_name: beta-route
    litellm_params: {model: upstream-b, api_key: stale-placeholder}
    model_info: {id: route-b, provider: relay, x-young-router-provider-key-id: slot-b, api_key_name: Beta}
  - model_name: unrelated
    litellm_params: {model: upstream-c, api_key: independent}
    model_info: {id: route-c, provider: relay}
"#
        )
        .unwrap();

        let affected = detach_relay_resource(
            &mut doc,
            &serde_json::json!({
                "station_id":"station-a",
                "account_id":"account-a",
                "resource_id":"resource-a"
            }),
        )
        .unwrap();

        assert_eq!(affected, 1);
        let route_a = &doc["model_list"][0];
        assert_eq!(route_a["model_info"]["x-young-router-model-enabled"], false);
        assert!(
            route_a["model_info"]
                .get("x-young-router-provider-key-id")
                .is_none()
        );
        assert!(route_a["model_info"].get("api_key_name").is_none());
        assert!(route_a["litellm_params"].get("api_key").is_none());
        assert_eq!(
            doc["model_list"][1]["model_info"]["x-young-router-provider-key-id"],
            "slot-b"
        );
        assert_eq!(
            doc["model_list"][1]["model_info"]["x-young-router-model-enabled"],
            serde_json::Value::Null
        );
        assert_eq!(
            doc["model_list"][2]["litellm_params"]["api_key"],
            "independent"
        );
        let slots = doc["providers"]["relay"]["x-young-router-relay-keys"]["slots"]
            .as_array()
            .unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0]["id"], "slot-b");
    }

    #[test]
    fn station_origin_sync_renames_bound_provider_and_preserves_route_overrides() {
        let mut doc = json!({
            "providers": {
                "Old Relay": {
                    "api_base": "https://old.example.test/v1",
                    "api_keys": [],
                    "x-young-router-provider-source": {
                        "kind": "relay",
                        "station_id": "station-a"
                    }
                },
                "unrelated": {
                    "api_base": "https://other.example.test/v1",
                    "x-young-router-provider-source": {"kind": "custom"}
                }
            },
            "model_list": [
                {
                    "model_name": "inherits",
                    "litellm_params": {"model": "openai/one"},
                    "model_info": {
                        "id": "one",
                        "provider": "Old Relay",
                        "supports_codex_persistent_mode": true,
                        "codex_persistent_turn_budget": 9
                    }
                },
                {
                    "model_name": "override",
                    "litellm_params": {
                        "model": "openai/two",
                        "api_base": "https://override.example.test/v1"
                    },
                    "model_info": {
                        "id": "two",
                        "provider": "Old Relay",
                        "supports_codex_persistent_mode": true
                    }
                }
            ]
        });

        let changed = sync_relay_station_origin(
            &mut doc,
            "station-a",
            "station-a",
            "https://new.example.test/",
            "New Relay",
        )
        .unwrap();

        assert_eq!(changed, 1);
        assert!(doc["providers"].get("Old Relay").is_none());
        assert_eq!(
            doc["providers"]["New Relay"]["api_base"],
            "https://new.example.test/v1"
        );
        assert_eq!(
            doc["providers"]["New Relay"]["x-young-router-provider-source"]["station_id"],
            "station-a"
        );
        assert_eq!(doc["model_list"][0]["model_info"]["provider"], "New Relay");
        assert_eq!(doc["model_list"][1]["model_info"]["provider"], "New Relay");
        assert_eq!(
            doc["model_list"][1]["litellm_params"]["api_base"],
            "https://override.example.test/v1"
        );
        assert!(
            doc["model_list"][0]["model_info"]
                .get("supports_codex_persistent_mode")
                .is_none()
        );
        assert!(
            doc["model_list"][0]["model_info"]
                .get("codex_persistent_turn_budget")
                .is_none()
        );
        assert_eq!(
            doc["providers"]["unrelated"]["api_base"],
            "https://other.example.test/v1"
        );
    }

    #[test]
    fn station_origin_sync_retargets_a_merged_station_without_adding_a_v1_suffix() {
        let mut doc = json!({
            "providers": {
                "relay-a": {
                    "api_base": "https://one.example.test",
                    "x-young-router-provider-source": {
                        "kind": "relay",
                        "station_id": "station-a"
                    }
                }
            },
            "model_list": [{
                "model_name": "one",
                "litellm_params": {"model": "openai/one"},
                "model_info": {"provider": "relay-a"}
            }]
        });

        let changed = sync_relay_station_origin(
            &mut doc,
            "station-a",
            "station-target",
            "https://two.example.test",
            "Two",
        )
        .unwrap();

        assert_eq!(changed, 1);
        assert_eq!(
            doc["providers"]["Two"]["api_base"],
            "https://two.example.test"
        );
        assert_eq!(
            doc["providers"]["Two"]["x-young-router-provider-source"]["station_id"],
            "station-target"
        );
        assert_eq!(doc["model_list"][0]["model_info"]["provider"], "Two");
    }

    fn dependency_doc() -> serde_json::Value {
        json!({
            "providers": {
                "relay": {
                    "api_base": "https://relay.example.test/v1",
                    "api_keys": [{"name":"Alpha","value":"sk-alpha"}],
                    "x-young-router-provider-source": {"kind":"relay","station_id":"station-a"},
                    "x-young-router-relay-keys": {
                        "version": 1,
                        "slots": [{
                            "id": "slot-alpha",
                            "api_key_name": "Alpha",
                            "source": {
                                "kind": "relay",
                                "station_id": "station-a",
                                "account_id": "account-a",
                                "resource_id": "resource-a"
                            }
                        }]
                    }
                }
            },
            "model_list": [{
                "model_name": "alpha",
                "litellm_params": {"model":"openai/alpha","api_key":"sk-alpha"},
                "model_info": {
                    "id": "route-alpha",
                    "provider": "relay",
                    "x-young-router-provider-key-id": "slot-alpha",
                    "api_key_name": "Alpha"
                }
            }]
        })
    }

    fn alpha_resource() -> serde_json::Value {
        json!([{
            "station_id":"station-a",
            "account_id":"account-a",
            "resource_id":"resource-a"
        }])
    }

    #[test]
    fn dependency_detach_materializes_an_independent_key_and_retires_the_relay_slot() {
        let mut doc = dependency_doc();
        let result =
            apply_relay_dependency_policy(&mut doc, &alpha_resource(), "detach", None).unwrap();
        assert_eq!(result["detached_models"], 1);
        assert_eq!(result["issues"], json!([]));
        assert_eq!(
            doc["providers"]["relay"]["api_keys"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            doc["providers"]["relay"]["api_keys"][0]["name"],
            "Alpha-independent"
        );
        assert_eq!(
            doc["providers"]["relay"]["api_keys"][0]["value"],
            "sk-alpha"
        );
        assert_eq!(
            doc["providers"]["relay"]["x-young-router-relay-keys"]["slots"][0]["source"],
            json!({"kind":"independent"})
        );
        let row = &doc["model_list"][0];
        assert_eq!(row["model_info"]["api_key_name"], "Alpha-independent");
        assert_eq!(row["litellm_params"]["api_key"], "sk-alpha");
        assert_eq!(row["model_info"]["x-young-router-order-mode"], "manual");
        let second =
            apply_relay_dependency_policy(&mut doc, &alpha_resource(), "detach", None).unwrap();
        assert_eq!(second["provider_key_count"], 0);
    }

    #[test]
    fn dependency_delete_and_detach_disabled_remove_the_bound_route_and_slot() {
        let mut deleted = dependency_doc();
        let result =
            apply_relay_dependency_policy(&mut deleted, &alpha_resource(), "delete", None).unwrap();
        assert_eq!(result["deleted_models"], 1);
        assert_eq!(deleted["model_list"], json!([]));
        assert_eq!(deleted["providers"]["relay"]["api_keys"], json!([]));
        assert_eq!(
            deleted["providers"]["relay"]["x-young-router-relay-keys"]["slots"],
            json!([])
        );

        let mut disabled = dependency_doc();
        let result = apply_relay_dependency_policy(
            &mut disabled,
            &alpha_resource(),
            "detach_disabled",
            None,
        )
        .unwrap();
        assert_eq!(result["disabled_detached_models"], 1);
        let row = &disabled["model_list"][0];
        assert_eq!(row["model_info"]["x-young-router-model-enabled"], false);
        assert_eq!(row["model_info"]["model_enabled"], false);
        assert!(
            row["model_info"]
                .get("x-young-router-provider-key-id")
                .is_none()
        );
        assert!(row["model_info"].get("api_key_name").is_none());
        assert!(row["litellm_params"].get("api_key").is_none());
        assert_eq!(disabled["providers"]["relay"]["api_keys"], json!([]));
    }

    #[test]
    fn dependency_rebind_moves_the_route_to_the_selected_relay_key() {
        let mut doc = dependency_doc();
        doc["model_list"][0]["litellm_params"]["api_base"] =
            json!("https://route-override.example.test/v1");
        doc["providers"]["target"] = json!({
            "api_base": "https://target.example.test/v1",
            "api_keys": [{"name":"Beta","value":"sk-beta"}],
            "x-young-router-provider-source": {"kind":"relay","station_id":"station-b"},
            "x-young-router-relay-keys": {
                "version": 1,
                "slots": [{"id":"slot-beta","api_key_name":"Beta","source":{
                    "kind":"relay","station_id":"station-b",
                    "account_id":"account-b","resource_id":"resource-b"
                }}]
            }
        });
        let result = apply_relay_dependency_policy(
            &mut doc,
            &alpha_resource(),
            "rebind",
            Some(&json!({"slot-alpha":"slot-beta"})),
        )
        .unwrap();
        assert_eq!(result["rebound_models"], 1);
        let row = &doc["model_list"][0];
        assert_eq!(row["model_info"]["provider"], "target");
        assert_eq!(
            row["model_info"]["x-young-router-provider-key-id"],
            "slot-beta"
        );
        assert_eq!(row["model_info"]["api_key_name"], "Beta");
        assert_eq!(row["litellm_params"]["api_key"], "sk-beta");
        assert!(row["litellm_params"].get("api_base").is_none());
        assert_eq!(doc["providers"]["relay"]["api_keys"], json!([]));
        assert_eq!(
            doc["providers"]["target"]["api_keys"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

/// Allocate a fresh credential reference in the same shape the original Core
/// uses for a provider account (``provider-auth-`` plus 32 hex characters).
pub(crate) fn new_provider_auth_ref() -> String {
    format!("provider-auth-{}", uuid::Uuid::new_v4().simple())
}

/// Every login-account reference one provider owns, in stored order.
///
/// Older documents omit ``auth_accounts`` and carry only the legacy single
/// credential reference, so deletion cleanup reads both shapes.
pub(crate) fn provider_account_refs(doc: &Value, provider_id: &str) -> Vec<String> {
    let Some(provider) = doc["providers"].get(provider_id) else {
        return Vec::new();
    };
    let mut refs: Vec<String> = provider["auth_accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|account| account["ref"].as_str())
        .map(str::trim)
        .filter(|reference| !reference.is_empty())
        .map(str::to_owned)
        .collect();
    if refs.is_empty() {
        let legacy = provider["x-young-router-provider-auth"]["credential_ref"]
            .as_str()
            .or_else(|| provider["auth_credential_ref"].as_str())
            .unwrap_or_default()
            .trim();
        if !legacy.is_empty() {
            refs.push(legacy.to_owned());
        }
    }
    refs
}

/// Add one login account to an OpenAI provider, as the original does when
/// ``service_provider.auth_start`` is called without an account.
///
/// Returns the new account's reference, or ``None`` when the provider is not
/// an ``openai_login`` provider.  Existing calls keep the first account as the
/// provider's legacy credential reference; a new account starts not serving
/// until its status read reports ``signed_in``.
pub(crate) fn append_login_account(doc: &mut Value, provider_id: &str) -> Option<String> {
    let provider = doc["providers"].get_mut(provider_id)?;
    if provider["x-young-router-provider-auth"]["kind"].as_str() != Some("openai_login") {
        return None;
    }
    let mut accounts: Vec<Value> = provider["auth_accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|account| !scalar_string(&account["ref"]).trim().is_empty())
        .cloned()
        .collect();
    if accounts.is_empty() {
        let legacy = scalar_string(&provider["x-young-router-provider-auth"]["credential_ref"])
            .trim()
            .to_owned();
        if !legacy.is_empty() {
            accounts.push(json!({"ref": legacy, "label": "", "enabled": true}));
        }
    }
    let reference = new_provider_auth_ref();
    accounts.push(json!({"ref": reference, "label": "", "enabled": false}));
    provider["auth_accounts"] = Value::Array(accounts);
    Some(reference)
}

/// Flip one OpenAI account's serving flag after a status read, matching the
/// original's per-account projection.  Returns whether the document changed.
pub(crate) fn set_login_account_serving(
    doc: &mut Value,
    provider_id: &str,
    account_ref: &str,
    serving: bool,
) -> bool {
    let Some(accounts) = doc["providers"]
        .get_mut(provider_id)
        .and_then(|provider| provider["auth_accounts"].as_array_mut())
    else {
        return false;
    };
    let Some(account) = accounts
        .iter_mut()
        .find(|account| scalar_string(&account["ref"]).trim() == account_ref)
    else {
        return false;
    };
    if (account["enabled"] != false) == serving {
        return false;
    }
    account["enabled"] = serving.into();
    true
}

/// Remove one OpenAI account and point its routes at the next remaining
/// account, or at no account when the provider has none left.
pub(crate) fn remove_login_account(doc: &mut Value, provider_id: &str, account_ref: &str) -> bool {
    let fallback = {
        let Some(provider) = doc["providers"].get_mut(provider_id) else {
            return false;
        };
        let Some(accounts) = provider["auth_accounts"].as_array_mut() else {
            return false;
        };
        let before = accounts.len();
        accounts.retain(|account| scalar_string(&account["ref"]).trim() != account_ref);
        if accounts.len() == before {
            return false;
        }
        let fallback = accounts
            .first()
            .map(|account| scalar_string(&account["ref"]).trim().to_owned())
            .unwrap_or_default();
        if accounts.is_empty() {
            if let Some(object) = provider.as_object_mut() {
                object.remove("auth_accounts");
                object.remove("auth_credential_ref");
            }
            if let Some(auth) = provider["x-young-router-provider-auth"].as_object_mut() {
                auth.remove("credential_ref");
            }
        } else if scalar_string(&provider["x-young-router-provider-auth"]["credential_ref"])
            == account_ref
            && !fallback.is_empty()
        {
            provider["x-young-router-provider-auth"]["credential_ref"] = fallback.clone().into();
            if provider.get("auth_credential_ref").is_some() {
                provider["auth_credential_ref"] = fallback.clone().into();
            }
        }
        fallback
    };
    if let Some(rows) = doc["model_list"].as_array_mut() {
        for row in rows {
            let info = &row["model_info"];
            if info["provider"].as_str() != Some(provider_id)
                || !scalar_string(&info["x-young-router-provider-key-id"])
                    .trim()
                    .is_empty()
                || !scalar_string(&info["api_key_name"]).trim().is_empty()
            {
                continue;
            }
            let secret = scalar_string(&row["litellm_params"]["api_key"]);
            let explicit = secret
                .trim()
                .strip_prefix(crate::provider_auth::MARKER)
                .map(str::trim)
                .filter(|reference| !reference.is_empty());
            let stored = scalar_string(&info["x-young-router-account-ref"])
                .trim()
                .to_owned();
            let selected = explicit.unwrap_or(stored.as_str());
            if selected != account_ref {
                continue;
            }
            forget_codex_persistent(row);
            if fallback.is_empty() {
                if let Some(info) = row["model_info"].as_object_mut() {
                    info.remove("x-young-router-account-ref");
                }
                if explicit.is_some()
                    && let Some(params) = row["litellm_params"].as_object_mut()
                {
                    params.remove("api_key");
                }
            } else {
                row["model_info"]["x-young-router-account-ref"] = fallback.clone().into();
                row["litellm_params"]["api_key"] =
                    format!("{}{fallback}", crate::provider_auth::MARKER).into();
            }
        }
    }
    true
}

/// A persistent-Codex declaration belongs to the upstream and credential of
/// one deployment.  Moving a route to another account makes that declaration
/// stale, so it is removed with the credential that stated it.
fn forget_codex_persistent(row: &mut Value) {
    let Some(info) = row["model_info"].as_object_mut() else {
        return;
    };
    info.remove("supports_codex_persistent_mode");
    info.remove("codex_persistent_turn_budget");
}

#[cfg(test)]
mod login_account_tests {
    use super::{
        append_login_account, remove_login_account, set_login_account_serving, update_model,
    };
    use serde_json::{Value, json};

    fn doc() -> Value {
        json!({
            "providers": {
                "codex": {
                    "x-young-router-provider-auth": {"kind": "openai_login", "credential_ref": "acct-1"},
                    "auth_accounts": [{"ref": "acct-1", "label": "primary", "enabled": true}],
                    "api_keys": []
                },
                "custom": {
                    "api_base": "https://example.test/v1",
                    "api_keys": [{"name": "default", "value": "secret"}]
                }
            },
            "model_list": [
                {
                    "model_name": "explicit-account",
                    "litellm_params": {"model": "openai/gpt-5.4"},
                    "model_info": {"id": "a1", "provider": "codex", "x-young-router-account-ref": "acct-2"}
                },
                {
                    "model_name": "default-account",
                    "litellm_params": {"model": "openai/gpt-5.1"},
                    "model_info": {"id": "a2", "provider": "codex"}
                },
                {
                    "model_name": "other-provider",
                    "litellm_params": {"model": "openai/other"},
                    "model_info": {"id": "a3", "provider": "custom", "x-young-router-account-ref": "acct-2"}
                }
            ]
        })
    }

    #[test]
    fn signing_in_again_appends_a_fresh_not_yet_serving_account() {
        let mut doc = doc();
        let reference = append_login_account(&mut doc, "codex").unwrap();
        assert!(reference.starts_with("provider-auth-"));
        assert_eq!(reference.len(), "provider-auth-".len() + 32);
        let accounts = doc["providers"]["codex"]["auth_accounts"]
            .as_array()
            .unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0]["ref"], "acct-1");
        assert_eq!(accounts[0]["enabled"], true);
        assert_eq!(accounts[1]["ref"], reference);
        assert_eq!(accounts[1]["enabled"], false);
        assert_eq!(accounts[1]["label"], "");
        let second = append_login_account(&mut doc, "codex").unwrap();
        assert_ne!(second, reference);
        assert_eq!(
            doc["providers"]["codex"]["auth_accounts"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn only_an_openai_login_provider_accepts_an_appended_account() {
        let mut doc = doc();
        assert_eq!(append_login_account(&mut doc, "custom"), None);
        assert_eq!(append_login_account(&mut doc, "missing"), None);
        assert!(doc["providers"]["custom"].get("auth_accounts").is_none());
    }

    #[test]
    fn status_reads_flip_only_the_named_accounts_serving_flag() {
        let mut doc = doc();
        let reference = append_login_account(&mut doc, "codex").unwrap();
        assert!(set_login_account_serving(
            &mut doc, "codex", &reference, true
        ));
        assert_eq!(
            doc["providers"]["codex"]["auth_accounts"][1]["enabled"],
            true
        );
        assert!(!set_login_account_serving(
            &mut doc, "codex", &reference, true
        ));
        assert!(set_login_account_serving(
            &mut doc, "codex", &reference, false
        ));
        assert!(!set_login_account_serving(
            &mut doc, "codex", "unknown", true
        ));
        assert_eq!(
            doc["providers"]["codex"]["auth_accounts"][0]["enabled"],
            true
        );
    }

    #[test]
    fn removing_an_account_moves_its_routes_to_the_first_remaining_account() {
        let mut doc = doc();
        let reference = append_login_account(&mut doc, "codex").unwrap();
        set_login_account_serving(&mut doc, "codex", &reference, true);
        // Point the explicit route at the newly appended account.
        doc["model_list"][0]["model_info"]["x-young-router-account-ref"] = reference.clone().into();
        doc["model_list"][0]["litellm_params"]["api_key"] =
            format!("young-router-auth:{reference}").into();
        doc["model_list"][0]["model_info"]["supports_codex_persistent_mode"] = true.into();
        assert!(remove_login_account(&mut doc, "codex", &reference));
        let accounts = doc["providers"]["codex"]["auth_accounts"]
            .as_array()
            .unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["ref"], "acct-1");
        assert_eq!(
            doc["model_list"][0]["model_info"]["x-young-router-account-ref"],
            "acct-1"
        );
        assert_eq!(
            doc["model_list"][0]["litellm_params"]["api_key"],
            "young-router-auth:acct-1"
        );
        assert_eq!(
            doc["providers"]["codex"]["x-young-router-provider-auth"]["credential_ref"],
            "acct-1"
        );
        // A route naming another provider's account is never touched.
        assert_eq!(
            doc["model_list"][2]["model_info"]["x-young-router-account-ref"],
            "acct-2"
        );
        assert!(
            doc["model_list"][0]["model_info"]
                .get("supports_codex_persistent_mode")
                .is_none()
        );
    }

    #[test]
    fn removing_the_last_account_clears_the_list_and_the_explicit_references() {
        let mut doc = doc();
        let reference = append_login_account(&mut doc, "codex").unwrap();
        doc["model_list"][0]["model_info"]["x-young-router-account-ref"] = reference.clone().into();
        doc["model_list"][0]["litellm_params"]["api_key"] =
            format!("young-router-auth:{reference}").into();
        assert!(remove_login_account(&mut doc, "codex", "acct-1"));
        assert!(remove_login_account(&mut doc, "codex", &reference));
        assert!(doc["providers"]["codex"].get("auth_accounts").is_none());
        assert!(
            doc["model_list"][0]["model_info"]
                .get("x-young-router-account-ref")
                .is_none()
        );
        assert!(
            doc["model_list"][0]["litellm_params"]
                .get("api_key")
                .is_none()
        );
    }

    #[test]
    fn route_account_is_exclusive_with_a_key_and_must_belong_to_the_provider() {
        let provider = json!({
            "x-young-router-provider-auth": {"kind":"openai_login", "credential_ref":"acct-1"},
            "auth_accounts": [{"ref":"acct-1","enabled":true}],
            "api_keys": [{"name":"platform","value":"sk-test"}],
            "x-young-router-relay-keys": {"version":1,"slots":[{"id":"key-1","api_key_name":"platform","source":{"kind":"independent"}}]}
        });
        let mut keyed = json!({
            "model_name":"keyed",
            "model_info":{"provider":"codex","x-young-router-provider-key-id":"key-1","api_key_name":"platform","x-young-router-account-ref":"acct-1"},
            "litellm_params":{"model":"openai/gpt-5"}
        });
        update_model(&mut keyed, &json!({}), &provider).unwrap();
        assert!(
            keyed["model_info"]
                .get("x-young-router-account-ref")
                .is_none()
        );
        let mut account = json!({
            "model_name":"account",
            "model_info":{"provider":"codex","x-young-router-account-ref":"missing"},
            "litellm_params":{"model":"chatgpt/gpt-5"}
        });
        let error = update_model(&mut account, &json!({}), &provider).unwrap_err();
        assert_eq!(
            error.to_string(),
            "The selected provider account is unavailable"
        );
    }

    #[test]
    fn route_edit_that_moves_the_credential_forgets_its_persistent_declaration() {
        let provider = json!({
            "x-young-router-provider-auth": {"kind":"openai_login", "credential_ref":"acct-1"},
            "auth_accounts": [{"ref":"acct-1","enabled":true},{"ref":"acct-2","enabled":true}],
            "api_keys": []
        });
        let mut row = json!({
            "model_name":"persistent",
            "model_info":{
                "provider":"codex",
                "x-young-router-account-ref":"acct-1",
                "supports_codex_persistent_mode":true,
                "codex_persistent_turn_budget":{"budget_seconds":900}
            },
            "litellm_params":{"model":"chatgpt/gpt-5"}
        });
        update_model(&mut row, &json!({"account_ref":"acct-2"}), &provider).unwrap();
        assert_eq!(row["model_info"]["x-young-router-account-ref"], "acct-2");
        assert!(
            row["model_info"]
                .get("supports_codex_persistent_mode")
                .is_none()
        );
        assert!(
            row["model_info"]
                .get("codex_persistent_turn_budget")
                .is_none()
        );
    }
}

#[cfg(test)]
mod managed_projection_tests {
    use super::*;

    #[test]
    fn inline_projection_keeps_distinct_route_bases_and_unbound_key_choice() {
        let mut doc = json!({
            "model_list": [
                {"model_name":"one","litellm_params":{"api_base":"https://one.example/v1","api_key":"key-one"},"model_info":{"id":"a1","provider":""}},
                {"model_name":"two","litellm_params":{"api_base":"https://two.example/v1","api_key":"key-two"},"model_info":{"id":"a2","provider":""}},
                {"model_name":"three","litellm_params":{"api_base":"https://three.example/v1","api_key":"key-three"},"model_info":{"id":"a3","provider":"","x-young-router-key-binding":"unbound"}}
            ]
        });
        project_inline_providers(&mut doc);
        assert_eq!(
            doc["providers"]["provider-1"]["api_base"],
            "https://one.example/v1"
        );
        assert_eq!(
            doc["model_list"][1]["litellm_params"]["api_base"],
            "https://two.example/v1"
        );
        assert_eq!(
            doc["model_list"][2]["litellm_params"]["api_base"],
            "https://three.example/v1"
        );
        assert_eq!(
            doc["providers"]["provider-1"]["api_keys"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            doc["model_list"][0]["model_info"]["api_key_name"],
            "default"
        );
        assert_eq!(doc["model_list"][1]["model_info"]["api_key_name"], "two");
        assert_eq!(
            doc["model_list"][2]["model_info"]["x-young-router-key-binding"],
            "unbound"
        );
        assert!(
            doc["model_list"][2]["model_info"]
                .get("api_key_name")
                .is_none()
        );
    }

    #[test]
    fn token_quantity_extras_remain_numeric_while_credentials_are_redacted() {
        let value = json!({"max_input_tokens":372000,"first_token_seconds":0.42,"access_token":"secret-value","output_tokens":31,"maxInputTokens":12000,"firstTokenMs":45,"privateKey":"key","configPath":"/private/local"});
        let projected = redacted_extra(&value, "");
        assert_eq!(projected["maxInputTokens"], 12000);
        assert_eq!(projected["firstTokenMs"], 45);
        assert_eq!(projected["privateKey"], "configured");
        assert_eq!(projected["configPath"], "configured");
        assert_eq!(projected["max_input_tokens"], 372000);
        assert_eq!(projected["first_token_seconds"], 0.42);
        assert_eq!(projected["output_tokens"], 31);
        assert_eq!(projected["access_token"], "configured");
    }

    #[test]
    fn unobserved_workbuddy_projection_states_nothing_and_reads_the_window_fresh() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let settings = crate::runtime::Runtime::open(root.path()).unwrap();
        let auth = crate::provider_auth::Runtime::open(root.path()).unwrap();
        let doc = json!({
            "providers": {
                "WorkBuddy QA": {
                    "enabled": true,
                    "api_base": "os.environ/YOUNG_ROUTER_WORKBUDDY_BASE",
                    "api_keys": [{"name":"WorkBuddy","value":"os.environ/YOUNG_ROUTER_WORKBUDDY_KEY"}],
                    "x-young-router-provider-auth": {
                        "kind": "workbuddy_login",
                        "credential_ref": "workbuddy"
                    },
                    "auth_accounts": [{"ref":"workbuddy","label":"WorkBuddy","enabled":true}]
                }
            },
            "model_list": []
        });
        let projection = summary(
            &doc,
            7,
            None,
            &config,
            &settings,
            &auth,
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeMap::new(),
        );
        assert_eq!(projection["service_account_recheck_seconds"], 60.0);
        let row = &projection["providers"][0];
        assert!(
            matches!(
                row["auth_status"].as_str(),
                Some("signed_out" | "unsupported")
            ),
            "{row}"
        );
        assert_eq!(row["auth_configured"], false);
        assert_eq!(row["auth_observed"], json!({}));
        assert_eq!(row["auth_observed_seconds_ago"], Value::Null);
        assert_eq!(row["api_key_configured"], true);

        std::fs::write(
            root.path().join("runtime-settings.env"),
            "YOUNG_ROUTER_SERVICE_ACCOUNT_RECHECK_SECONDS=15\n",
        )
        .unwrap();
        let updated = summary(
            &doc,
            8,
            None,
            &config,
            &settings,
            &auth,
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeMap::new(),
        );
        assert_eq!(updated["service_account_recheck_seconds"], 15.0);
    }
}

#[cfg(test)]
mod route_identity_tests {
    use super::{model_info_extras, update_model};
    use crate::model_capabilities::{catalog_capabilities, normalize_new_model_capabilities};
    use serde_json::{Value, json};

    fn provider() -> Value {
        json!({
            "enabled": true,
            "api_base": "https://example.test/v1",
            "api_keys": [{"name":"default","value":"secret"}],
            "x-young-router-relay-keys": {
                "version": 1,
                "slots": [{"id":"key-1","api_key_name":"default","source":{"kind":"independent"}}]
            },
            "x-young-router-provider-auth": {"kind":"api_key"}
        })
    }

    fn row(model: &str, surface: &str, mode: &str) -> Value {
        json!({
            "model_name": "public",
            "model_info": {
                "id": "route-1",
                "provider": "demo",
                "upstream_url_surface": surface,
                "upstream_protocol_mode": mode
            },
            "litellm_params": {"model": model}
        })
    }

    #[test]
    fn model_patch_canonicalizes_newly_edited_upstream_ids() {
        let provider = provider();

        let mut llama = row("openai/previous-model", "openai/chat", "fixed");
        update_model(
            &mut llama,
            &json!({"upstream_model":"meta-llama/Llama"}),
            &provider,
        )
        .unwrap();
        assert_eq!(llama["litellm_params"]["model"], "openai/meta-llama/Llama");

        let mut azure = row("openai/gpt-4o", "openai/chat", "fixed");
        update_model(
            &mut azure,
            &json!({"upstream_model":"azure/gpt-4o"}),
            &provider,
        )
        .unwrap();
        assert_eq!(azure["litellm_params"]["model"], "azure/gpt-4o");

        let mut anthropic = row("openai/claude-3", "openai/chat", "fallback");
        update_model(
            &mut anthropic,
            &json!({
                "upstream_model":"claude-3",
                "upstream_url_surface":"anthropic"
            }),
            &provider,
        )
        .unwrap();
        assert_eq!(anthropic["litellm_params"]["model"], "anthropic/claude-3");
    }

    #[test]
    fn changing_a_fallback_model_reinfers_the_surface_before_canonicalizing() {
        let mut route = row("openai/claude-3", "anthropic", "fallback");
        update_model(&mut route, &json!({"upstream_model":"gpt-5"}), &provider()).unwrap();
        assert_eq!(
            route["model_info"]["upstream_url_surface"],
            "openai/responses"
        );
        assert_eq!(route["litellm_params"]["model"], "openai/gpt-5");
    }

    #[test]
    fn catalog_capabilities_follow_aliases_containers_lists_and_canonical_precedence() {
        let model = json!({
            "supports_web_search": false,
            "hasWebSearchTool": true,
            "supports_compaction": true,
            "metadata": {
                "supports_responses_web_search": true,
                "supports_web_search": true
            },
            "tools": [{"type": "web_search_preview"}]
        });
        assert_eq!(
            Value::Object(catalog_capabilities(&model)),
            json!({
                "supports_web_search": false,
                "supports_responses_web_search": true,
                "supports_responses_compaction": true
            })
        );
        assert_eq!(
            Value::Object(catalog_capabilities(
                &json!({"supported_tools":["OpenRouter-Web-Search"]})
            )),
            json!({"supports_web_search": true})
        );
        assert_eq!(
            Value::Object(catalog_capabilities(
                &json!({"supported_parameters":["temperature"]})
            )),
            json!({})
        );

        let mut imported = json!({
            "supports_compaction": true,
            "supports_responses_web_search": false,
            "model_info_extra": {
                "supports_compaction": false,
                "future_info": "keep"
            }
        });
        normalize_new_model_capabilities(&mut imported).unwrap();
        assert_eq!(
            imported,
            json!({
                "model_info_extra": {
                    "supports_responses_compaction": true,
                    "supports_responses_web_search": false,
                    "future_info": "keep"
                }
            })
        );
    }

    #[test]
    fn route_extras_never_expose_or_overwrite_owned_bindings() {
        let info = json!({
            "id": "route-1",
            "provider": "demo",
            "route_key": "internal",
            "api_key_name": "default",
            "x-young-router-provider-key-id": "key-1",
            "x-young-router-account-ref": "acct-1",
            "supports_responses_compaction": true,
            "future_info": "keep"
        });
        assert_eq!(
            Value::Object(model_info_extras(&info)),
            json!({
                "supports_responses_compaction": true,
                "future_info": "keep"
            })
        );
        let mut route = row("openai/gpt-5", "openai/responses", "fixed");
        update_model(
            &mut route,
            &json!({"model_info_extra":{
                "id":"overwritten",
                "provider":"other",
                "supports_web_search":true,
                "future_info":"keep"
            }}),
            &provider(),
        )
        .unwrap();
        assert_eq!(route["model_info"]["id"], "route-1");
        assert_eq!(route["model_info"]["provider"], "demo");
        assert_eq!(route["model_info"]["supports_web_search"], true);
        assert_eq!(route["model_info"]["future_info"], "keep");
    }

    #[test]
    fn model_type_patch_sets_and_clears_the_route_mode() {
        let mut route = row("openai/qwen-image", "openai/chat", "fallback");
        update_model(
            &mut route,
            &json!({"model_info_extra":{"mode":"image_generation"}}),
            &provider(),
        )
        .unwrap();
        assert_eq!(route["model_info"]["mode"], "image_generation");
        assert_eq!(
            model_info_extras(&route["model_info"])["mode"],
            "image_generation"
        );

        assert!(
            update_model(
                &mut route,
                &json!({"model_info_extra":{"mode":"not-a-model-type"}}),
                &provider(),
            )
            .is_err()
        );

        update_model(
            &mut route,
            &json!({"model_info_extra":{"mode":null}}),
            &provider(),
        )
        .unwrap();
        assert!(route["model_info"].get("mode").is_none());
    }
}

#[cfg(test)]
mod remembered_media_projection_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn summary_uses_remembered_image_and_video_generators_for_probe_surfaces() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("router.yaml");
        let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: remembered-image
    litellm_params: {model: openai/new-painter}
    model_info: {id: 2234abcd, provider: relay, api_key_name: primary}
  - model_name: remembered-video
    litellm_params: {model: openai/new-cog}
    model_info: {id: 2234abce, provider: relay, api_key_name: primary}
  - model_name: plain-chat
    litellm_params: {model: openai/plain-model}
    model_info: {id: 2234abcf, provider: relay, api_key_name: primary}
"#;
        let doc: Value = serde_yaml::from_str(raw).unwrap();
        let mut committed = doc.clone();
        committed["model_list"] = json!([]);
        std::fs::write(&config_path, serde_yaml::to_string(&committed).unwrap()).unwrap();
        crate::model_contexts::remember_listing_generators(
            &config_path,
            &["new-cog".to_owned()],
            &["new-painter".to_owned()],
        );
        let settings = crate::runtime::Runtime::open(root.path()).unwrap();
        let auth = crate::provider_auth::Runtime::open(root.path()).unwrap();
        let projection = summary(
            &doc,
            1,
            None,
            &config_path,
            &settings,
            &auth,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        let models = projection["providers"][0]["models"].as_array().unwrap();
        let model = |name: &str| {
            models
                .iter()
                .find(|model| model["name"] == name)
                .unwrap_or_else(|| panic!("missing {name}: {projection}"))
        };

        let image = model("remembered-image");
        assert_eq!(image["serves_images"], true);
        assert_eq!(image["serves_video"], false);
        assert_eq!(image["probe_surfaces"], json!(["openai/images"]));
        assert_eq!(image["deep_probe"]["reason"], "images");

        let video = model("remembered-video");
        assert_eq!(video["serves_images"], false);
        assert_eq!(video["serves_video"], true);
        assert_eq!(video["probe_surfaces"], json!(["openai/videos"]));
        assert_eq!(video["deep_probe"]["reason"], "videos");

        let chat = model("plain-chat");
        assert_eq!(chat["serves_images"], false);
        assert_eq!(chat["serves_video"], false);
        assert_eq!(
            chat["probe_surfaces"],
            json!(["openai/responses", "openai/chat", "anthropic"])
        );
    }
}

#[cfg(test)]
mod provider_action_parity_tests {
    use super::*;

    fn action(kind: &str, payload: Value) -> Value {
        json!({"type": kind, "payload": payload})
    }

    #[test]
    fn raw_replace_and_provider_clear_key_obey_the_provider_contract() {
        let mut doc = json!({"providers":{},"model_list":[]});
        dispatch(
            &mut doc,
            &action(
                "replace",
                json!({
                    "config": "general_settings: {master_key: client}\nproviders:\n  relay:\n    api_base: https://relay.example/v1\n    api_keys: [{name: Default, value: sk-old}]\nmodel_list:\n  - model_name: alpha\n    litellm_params: {model: openai/alpha, api_key: sk-old}\n    model_info: {id: aaaaaaaa, provider: relay, api_key_name: Default, supports_codex_persistent_mode: true}\n"
                }),
            ),
            None,
        )
        .unwrap();
        assert_eq!(doc["model_list"][0]["model_name"], "alpha");

        clear_provider_keys(&mut doc, &json!({"provider_id":"relay"})).unwrap();
        assert_eq!(doc["providers"]["relay"]["api_keys"], json!([]));
        assert_eq!(doc["providers"]["relay"]["api_key"], "");
        assert_eq!(
            doc["providers"]["relay"]["x-young-router-relay-keys"]["slots"],
            json!([])
        );
        assert!(
            doc["model_list"][0]["litellm_params"]
                .get("api_key")
                .is_none()
        );
        assert!(
            doc["model_list"][0]["model_info"]
                .get("supports_codex_persistent_mode")
                .is_none()
        );
    }

    #[test]
    fn provider_and_model_moves_preserve_stable_rows() {
        let mut doc = json!({
            "providers": {
                "one": {"api_base":"https://one.example/v1","api_keys":[]},
                "two": {"api_base":"https://two.example/v1","api_keys":[]}
            },
            "model_list": [
                {"model_name":"first","litellm_params":{"model":"openai/a"},"model_info":{"id":"11111111","provider":"one"}},
                {"model_name":"second","litellm_params":{"model":"openai/b"},"model_info":{"id":"22222222","provider":"one"}}
            ]
        });
        dispatch(
            &mut doc,
            &action(
                "provider.move",
                json!({"provider_id":"two","direction":"up"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(
            doc["providers"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            vec!["two", "one"]
        );
        dispatch(
            &mut doc,
            &action("model-move", json!({"provider_id":"one","from":0,"to":1})),
            None,
        )
        .unwrap();
        assert_eq!(doc["model_list"][0]["model_name"], "second");
        assert_eq!(doc["model_list"][1]["model_name"], "first");
    }

    #[test]
    fn relay_link_and_detach_follow_the_provider_key_slot() {
        let mut doc = json!({
            "providers": {
                "relay": {
                    "api_base":"https://relay.example/v1",
                    "api_keys":[
                        {"name":"Default","value":"sk-default"},
                        {"name":"Relay","value":"sk-relay"}
                    ],
                    "x-young-router-relay-keys":{
                        "version":1,
                        "slots":[
                            {"id":"slot-default","api_key_name":"Default","source":{"kind":"independent"}},
                            {"id":"slot-relay","api_key_name":"Relay","source":{"kind":"relay","station_id":"s","account_id":"a","resource_id":"r"}}
                        ]
                    }
                }
            },
            "model_list": [{
                "model_name":"alpha",
                "litellm_params":{"model":"openai/alpha","api_key":"sk-default"},
                "model_info":{"id":"aaaaaaaa","provider":"relay","api_key_name":"Default","x-young-router-provider-key-id":"slot-default","supports_codex_persistent_mode":true}
            }]
        });
        dispatch(
            &mut doc,
            &action(
                "model_rebind_relay_key",
                json!({"provider_id":"relay","model_id":"aaaaaaaa","provider_key_id":"slot-relay"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(
            doc["model_list"][0]["model_info"]["x-young-router-provider-key-id"],
            "slot-relay"
        );
        assert_eq!(
            doc["model_list"][0]["litellm_params"]["api_key"],
            "sk-relay"
        );
        assert!(
            doc["model_list"][0]["model_info"]
                .get("supports_codex_persistent_mode")
                .is_none()
        );

        dispatch(
            &mut doc,
            &action(
                "model.detach_relay_key",
                json!({"provider_id":"relay","model_id":"aaaaaaaa","api_key_name":"Detached"}),
            ),
            None,
        )
        .unwrap();
        let row = &doc["model_list"][0];
        assert_eq!(row["model_info"]["api_key_name"], "Detached");
        assert_eq!(row["litellm_params"]["api_key"], "sk-relay");
        assert_eq!(row["model_info"]["x-young-router-order-mode"], "manual");
        let detached_id = row["model_info"]["x-young-router-provider-key-id"]
            .as_str()
            .unwrap();
        let provider_key = doc["providers"]["relay"]["api_keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|key| key["id"] == detached_id)
            .unwrap();
        assert_eq!(provider_key["name"], "Detached");
        assert_eq!(provider_key["value"], "sk-relay");
    }

    #[test]
    fn discard_added_drops_only_rows_missing_from_the_disk_baseline() {
        let baseline = "providers:\n  relay: {api_keys: []}\nmodel_list:\n  - model_name: saved\n    litellm_params: {model: openai/saved}\n    model_info: {id: aaaaaaaa, provider: relay}\n";
        let mut doc: Value = serde_yaml::from_str(baseline).unwrap();
        doc["model_list"].as_array_mut().unwrap().push(json!({
            "model_name":"new",
            "litellm_params":{"model":"openai/new"},
            "model_info":{"id":"bbbbbbbb","provider":"relay"}
        }));
        dispatch_with_baseline(
            &mut doc,
            &action(
                "model_discard_added",
                json!({"provider_id":"relay","model_ids":["bbbbbbbb"]}),
            ),
            None,
            Some(baseline),
        )
        .unwrap();
        assert_eq!(doc["model_list"].as_array().unwrap().len(), 1);
        assert_eq!(doc["model_list"][0]["model_name"], "saved");
    }

    #[test]
    fn relay_dependency_policy_dispatch_releases_the_bound_route() {
        let mut doc = json!({
            "providers": {
                "relay": {
                    "api_base":"https://relay.example/v1",
                    "api_keys":[{"name":"Alpha","value":"sk-alpha"}],
                    "x-young-router-relay-keys":{
                        "version":1,
                        "slots":[{
                            "id":"slot-alpha",
                            "api_key_name":"Alpha",
                            "source":{"kind":"relay","station_id":"s","account_id":"a","resource_id":"r"}
                        }]
                    }
                }
            },
            "model_list":[{
                "model_name":"alpha",
                "litellm_params":{"model":"openai/alpha","api_key":"sk-alpha"},
                "model_info":{"id":"aaaaaaaa","provider":"relay","api_key_name":"Alpha","x-young-router-provider-key-id":"slot-alpha"}
            }]
        });
        let outcome = dispatch(
            &mut doc,
            &action(
                "relay/apply-dependency-policy",
                json!({
                    "resources":[{"station_id":"s","account_id":"a","resource_id":"r"}],
                    "policy":"delete"
                }),
            ),
            None,
        )
        .unwrap();
        assert_eq!(outcome["policy"], "delete");
        assert_eq!(outcome["deleted_models"], 1);
        assert_eq!(doc["model_list"], json!([]));
        assert_eq!(doc["providers"]["relay"]["api_keys"], json!([]));
    }

    #[test]
    fn relay_import_joins_the_bound_provider_and_then_updates_its_route() {
        let mut doc = json!({
            "providers": {
                "My Relay": {
                    "enabled":true,
                    "api_base":"https://old.example/v1",
                    "api_keys":[],
                    "x-young-router-relay-keys":{"version":1,"slots":[]},
                    "x-young-router-provider-source":{"kind":"relay","station_id":"station-a"}
                }
            },
            "model_list": [],
            "litellm_settings": {"public_model_groups":[]}
        });
        let source = json!({
            "station_id":"station-a",
            "account_id":"account-a",
            "resource_id":"resource-a",
            "provider_name":"relay-station-a",
            "api_base":"https://relay.example.test/v1",
            "api_key_name":"Relay Key",
            "api_key":"sk-imported",
            "source_models":["Vendor/Chat", {"id":"Vendor/Chat"}],
            "order_mode":"relay_multiplier",
            "manual_order":7,
            "multiplier":1.25
        });
        let summary = dispatch(
            &mut doc,
            &action(
                "providers.relay_import",
                json!({"sources":[source],"import_mode":"linked"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(
            summary,
            json!({
                "operation":"relay_import",
                "import_mode":"linked",
                "resource_count":1,
                "provider_key_count":1,
                "model_count":1,
                "updated_model_count":0
            })
        );
        assert_eq!(doc["providers"].as_object().unwrap().len(), 1);
        let provider = &doc["providers"]["My Relay"];
        assert_eq!(provider["api_base"], "https://relay.example.test/v1");
        assert_eq!(provider["api_keys"][0]["name"], "Relay Key");
        assert_eq!(provider["api_keys"][0]["value"], "sk-imported");
        assert_eq!(
            provider["x-young-router-relay-keys"]["slots"][0]["source"],
            json!({"kind":"relay","station_id":"station-a","account_id":"account-a","resource_id":"resource-a"})
        );
        let row = &doc["model_list"][0];
        assert_eq!(row["model_name"], "vendor/chat");
        assert_eq!(row["litellm_params"]["model"], "openai/Vendor/Chat");
        assert_eq!(row["litellm_params"]["api_key"], "sk-imported");
        assert_eq!(
            row["model_info"]["upstream_url_surface"],
            "openai/responses"
        );
        assert_eq!(
            row["model_info"]["x-young-router-order-mode"],
            "relay_multiplier"
        );
        assert_eq!(row["model_info"]["x-young-router-manual-order"], 7);
        assert_eq!(row["model_info"]["effective_order"], 1.25);
        assert_eq!(
            doc["litellm_settings"]["public_model_groups"],
            json!(["vendor/chat"])
        );

        let updated = dispatch(
            &mut doc,
            &action("relay_import", json!({"sources":[source]})),
            None,
        )
        .unwrap();
        assert_eq!(updated["provider_key_count"], 0);
        assert_eq!(updated["model_count"], 0);
        assert_eq!(updated["updated_model_count"], 1);
        assert_eq!(doc["model_list"].as_array().unwrap().len(), 1);
        assert_eq!(
            doc["providers"]["My Relay"]["api_keys"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn relay_import_independent_mode_creates_a_new_key_and_validates_inputs() {
        let mut doc = json!({"providers":{},"model_list":[]});
        let summary = dispatch(
            &mut doc,
            &action(
                "relay_import",
                json!({
                    "import_mode":" independent ",
                    "sources":[{
                        "source":{"kind":"relay","station_id":"s","account_id":"a","resource_id":"r"},
                        "provider_name":"relay-copy",
                        "api_base":"https://copy.example/v1",
                        "name":"Copy",
                        "models":["Chat"],
                        "order_mode":"relay_multiplier",
                        "manual_order":3,
                        "multiplier":2
                    }]
                }),
            ),
            None,
        )
        .unwrap();
        assert_eq!(summary["import_mode"], "independent");
        assert_eq!(summary["provider_key_count"], 1);
        let provider = &doc["providers"]["relay-copy"];
        assert_eq!(
            provider["x-young-router-relay-keys"]["slots"][0]["source"],
            json!({"kind":"independent"})
        );
        let row = &doc["model_list"][0];
        assert_eq!(row["model_info"]["x-young-router-order-mode"], "manual");
        assert_eq!(row["model_info"]["effective_order"], 3);
        assert_eq!(row["litellm_params"]["order"], 3);

        let invalid_mode = dispatch(
            &mut doc,
            &action(
                "relay_import",
                json!({"import_mode":"copy","sources":[{"station_id":"s","account_id":"a","resource_id":"r"}]}),
            ),
            None,
        )
        .unwrap_err();
        assert_eq!(invalid_mode.to_string(), "Relay import mode is invalid");
        let invalid_catalog = dispatch(
            &mut doc,
            &action(
                "relay_import",
                json!({"sources":[{"station_id":"s","account_id":"a","resource_id":"r","models":"chat"}]}),
            ),
            None,
        )
        .unwrap_err();
        assert_eq!(
            invalid_catalog.to_string(),
            "Relay model catalog is invalid"
        );
    }
}
