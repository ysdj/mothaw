//! Rust port of the provider-chain functions used from dsh-vision-router.
//!
//! The router owns request execution and image rewriting. This module supplies the
//! provider rows that the upstream package previously produced at runtime.
use serde_json::{Value, json};

const OVH_BASE: &str = "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1";
include!("generated/vision.rs");

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn nonempty_string<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn loopback_base(value: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}

fn local_only(config: &Value) -> bool {
    config["localOnlyVision"] == true
}

fn provider_row(name: &str, base: &str, model: &str, max_tokens: i64) -> Value {
    json!({
        "name": name,
        "base_url": base,
        "model": model,
        "api_key": "",
        "api_key_env": "",
        "format": "openai",
        "max_tokens": max_tokens,
        "temperature": null,
        "top_p": null,
        "reasoning_effort": null
    })
}

fn append_pair(rows: &mut Vec<Value>, entry: &Value) {
    let Some(provider) = nonempty_string(entry, "provider") else {
        return;
    };
    let Some(model) = nonempty_string(entry, "model") else {
        return;
    };
    let ovh = matches!(
        provider.to_ascii_lowercase().as_str(),
        "vision-http" | "ovh" | "ovhcloud"
    );
    if ovh
        && (model.to_ascii_lowercase().starts_with("local-ollama/")
            || model.to_ascii_lowercase().starts_with("local-lmstudio/"))
    {
        return;
    }
    let base = if ovh {
        OVH_BASE
    } else if provider.starts_with("http://") || provider.starts_with("https://") {
        provider
    } else {
        return;
    };
    let mut names = vec![model.to_owned()];
    names.extend(
        array(&entry["fallbacks"])
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    for name in names {
        let name = name.trim();
        let name = if ovh {
            name.strip_prefix("ovh/").unwrap_or(name)
        } else {
            name.strip_prefix(&format!("{}/", provider.trim_end_matches('/')))
                .unwrap_or(name)
        };
        if name.is_empty() {
            continue;
        }
        let mut row = entry.clone();
        row["name"] = provider.into();
        row["baseURL"] = base.into();
        row["model"] = name.into();
        rows.push(row);
    }
}

fn http_providers(config: &Value, allow_default: bool) -> Vec<Value> {
    let configured: Vec<Value> = array(&config["httpProviders"])
        .iter()
        .filter(|row| row["baseURL"].is_string() && row["model"].is_string())
        .cloned()
        .collect();
    if local_only(config) {
        return configured
            .into_iter()
            .filter(|row| nonempty_string(row, "baseURL").is_some_and(loopback_base))
            .collect();
    }
    if !allow_default {
        return configured;
    }
    if configured.is_empty() {
        return DEFAULT_HTTP_PROVIDERS
            .iter()
            .map(|&(model, name, max_tokens)| {
                let mut row = provider_row(name, OVH_BASE, model, max_tokens);
                row["baseURL"] = OVH_BASE.into();
                row
            })
            .collect();
    }
    let seen: std::collections::HashSet<String> = configured
        .iter()
        .map(|row| {
            format!(
                "{}/{}",
                row["name"].as_str().unwrap_or(""),
                row["model"].as_str().unwrap_or("")
            )
        })
        .collect();
    let mut rows = configured;
    rows.extend(
        DEFAULT_HTTP_PROVIDERS
            .iter()
            .filter_map(|&(model, name, max_tokens)| {
                (!seen.contains(&format!("{name}/{model}"))).then(|| {
                    let mut row = provider_row(name, OVH_BASE, model, max_tokens);
                    row["baseURL"] = OVH_BASE.into();
                    row
                })
            }),
    );
    rows
}

fn local_providers(config: &Value, backend: &str) -> Vec<Value> {
    if backend == "api" {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let ollama = &config["localOllama"];
    if ollama["enabled"] == true {
        let base = nonempty_string(ollama, "baseURL").unwrap_or("http://127.0.0.1:11434/v1");
        if !local_only(config) || loopback_base(base) {
            let model = nonempty_string(ollama, "model").unwrap_or("qwen2.5vl");
            let max_tokens = ollama["maxTokens"].as_i64().unwrap_or(4096);
            let mut row = provider_row("local-ollama", base, model, max_tokens);
            let effort = ollama["reasoningEffort"].as_str().unwrap_or("none");
            if effort != "provider_default" {
                row["reasoning_effort"] =
                    if ["none", "low", "medium", "high", "max"].contains(&effort) {
                        effort.into()
                    } else {
                        "none".into()
                    };
            }
            if ollama["format"] == "anthropic" {
                row["format"] = "anthropic".into();
            }
            copy_sampling(ollama, &mut row);
            rows.push(row);
        }
    }
    let studio = &config["localLmStudio"];
    if studio["enabled"] == true {
        let base = nonempty_string(studio, "baseURL").unwrap_or("http://localhost:1234/v1");
        let model = studio["model"].as_str().unwrap_or_default().trim();
        if !model.is_empty() && (!local_only(config) || loopback_base(base)) {
            let mut row = provider_row(
                "local-lmstudio",
                base,
                model,
                studio["maxTokens"].as_i64().unwrap_or(4096),
            );
            if studio["format"] == "anthropic" {
                row["format"] = "anthropic".into();
            }
            if studio["format"] == "lmstudio" {
                row["format"] = "lmstudio".into();
                if let Some(effort) = studio["reasoningEffort"]
                    .as_str()
                    .filter(|effort| ["none", "low", "medium", "high", "max"].contains(effort))
                {
                    row["reasoning_effort"] = effort.into();
                }
            }
            copy_sampling(studio, &mut row);
            rows.push(row);
        }
    }
    rows
}

fn copy_sampling(source: &Value, row: &mut Value) {
    for (source_key, target_key) in [("temperature", "temperature"), ("top_p", "top_p")] {
        if source[source_key].is_number() {
            row[target_key] = source[source_key].clone();
        }
    }
}

/// Return the same ordered provider rows the adapter consumes from upstream.
pub(crate) fn providers(config: &Value, backend: &str, free_fallback: bool) -> Vec<Value> {
    if backend == "off" {
        return Vec::new();
    }
    let mut rows = local_providers(config, backend);
    if backend != "local" {
        for key in ["providers", "httpProviders"] {
            for entry in array(&config[key]) {
                if ["baseURL", "baseUrl", "base_url", "api_base"]
                    .iter()
                    .any(|field| entry[field].is_string())
                {
                    rows.push(entry.clone());
                } else if key == "providers" {
                    append_pair(&mut rows, entry);
                }
            }
        }
        if config["provider"].is_object() {
            rows.push(config["provider"].clone());
        } else if config["provider"].is_string() && config["model"].is_string() {
            append_pair(&mut rows, config);
        }
        if free_fallback {
            rows.extend(http_providers(config, true));
        }
    }
    let mut seen = std::collections::HashSet::new();
    rows.retain(|row| {
        let base = ["baseURL", "baseUrl", "base_url", "api_base"]
            .iter()
            .find_map(|key| row[key].as_str())
            .unwrap_or_default()
            .trim_end_matches('/');
        let model = row["model"].as_str().unwrap_or_default().trim();
        let name = row["name"].as_str().unwrap_or("configured");
        !base.is_empty()
            && !model.is_empty()
            && (!local_only(config) || loopback_base(base))
            && seen.insert((base.to_owned(), model.to_owned(), name.to_owned()))
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_upstream_default_chain_is_ordered_and_uses_latest_rows() {
        let rows = providers(&json!({}), "auto", true);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["model"], "Qwen3.5-397B-A17B");
        assert_eq!(rows[3]["model"], "Qwen3.5-9B");
        assert!(rows.iter().all(|row| row["max_tokens"] == 4096));
    }

    #[test]
    fn configured_provider_precedes_unshadowed_free_models() {
        let rows = providers(
            &json!({"httpProviders":[{"baseURL":"https://paid.example/v1","model":"paid"}]}),
            "auto",
            true,
        );
        assert_eq!(rows[0]["model"], "paid");
        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn equal_endpoint_and_model_rows_keep_distinct_named_providers() {
        let rows = providers(
            &json!({"providers":[
                {"name":"first","baseURL":"https://shared.example/v1","model":"same"},
                {"name":"second","baseURL":"https://shared.example/v1","model":"same"}
            ]}),
            "api",
            false,
        );
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn local_only_drops_remote_provider_rows() {
        let rows = providers(
            &json!({"localOnlyVision":true,"localOllama":{"enabled":true},"httpProviders":[{"baseURL":"https://public.example/v1","model":"remote"}]}),
            "auto",
            true,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "local-ollama");
    }

    #[test]
    fn lm_studio_requires_a_model_id() {
        let rows = providers(&json!({"localLmStudio":{"enabled":true}}), "local", true);
        assert!(rows.is_empty());
    }
}
