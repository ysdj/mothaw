use crate::core::Failure;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

type ImportResult<T> = Result<T, Failure>;

const INPUT_LIMIT: usize = 2 * 1024 * 1024;
const SQL_INPUT_LIMIT: usize = 64 * 1024 * 1024;
const MAX_PROVIDERS: usize = 500;
const MAX_MODELS: usize = 5_000;
const MAX_API_KEYS: usize = 5_000;
const MAX_BASE_URL_CHARS: usize = 2_048;
const MAX_LABEL_CHARS: usize = 512;
const MAX_SECRET_CHARS: usize = 8_192;
const BASE_URL_KEYS: &[&str] = &[
    "api_base",
    "base_url",
    "openai_base_url",
    "url",
    "endpoint",
    "apiBase",
    "baseUrl",
    "baseURL",
    "api-base",
    "base-url",
];
const PROVIDER_NAME_KEYS: &[&str] = &[
    "name",
    "provider",
    "provider_name",
    "id",
    "label",
    "providerName",
    "provider-name",
];
const MODEL_NAME_KEYS: &[&str] = &[
    "litellm_model",
    "upstream_model",
    "model",
    "id",
    "model_id",
    "modelName",
    "model-name",
];
const E_UNSUPPORTED_EXT: Failure = (
    "invalid_package",
    "Select a .toml, .yaml, .yml, or .json configuration file, or a CC Switch .sql export.",
);
const E_UNREADABLE: Failure = (
    "invalid_package",
    "The selected configuration could not be read.",
);
const E_NOT_REGULAR: Failure = (
    "invalid_package",
    "The selected configuration must be a regular file.",
);
const E_TOO_LARGE: Failure = (
    "invalid_package",
    "The selected configuration is too large to import.",
);
const E_NOT_UTF8: Failure = (
    "invalid_package",
    "The selected configuration must be UTF-8 text.",
);
const E_FORMAT: Failure = (
    "invalid_package",
    "The selected configuration has an unsupported format.",
);
const E_ROOT_OBJECT: Failure = (
    "invalid_package",
    "The selected configuration must contain an object at its root.",
);
const E_TOO_MANY: Failure = (
    "invalid_package",
    "The selected configuration contains too many providers or models.",
);
const E_TOO_MANY_KEYS: Failure = (
    "invalid_package",
    "The selected configuration contains too many API keys.",
);
const E_NOT_CC_SWITCH: Failure = (
    "invalid_package",
    "The selected SQL file is not a CC Switch export.",
);

fn text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn label(value: Option<&Value>, limit: usize) -> String {
    let value = text(value);
    if value.is_empty()
        || value.chars().count() > limit
        || value.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
    {
        String::new()
    } else {
        value
    }
}

fn mapping(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn items(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn first_text(source: &Value, keys: &[&str]) -> String {
    for key in keys {
        let value = label(source.get(*key), MAX_LABEL_CHARS);
        if !value.is_empty() {
            return value;
        }
    }
    String::new()
}

fn explicit_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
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

fn boolean(value: Option<&Value>, default: bool) -> bool {
    explicit_bool(value).unwrap_or(default)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn first_truthy<'a>(source: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| source.get(*key))
        .find(|value| truthy(value))
}

fn usable_secret(value: Option<&Value>) -> String {
    let value = text(value);
    if value.is_empty()
        || value.chars().count() > MAX_SECRET_CHARS
        || value.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
    {
        return String::new();
    }
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("os.environ/")
        || lower.starts_with("env:")
        || value.starts_with("${")
        || value.starts_with('$')
    {
        return String::new();
    }
    value
}

fn valid_base_url(value: Option<&Value>) -> String {
    let raw = text(value);
    let base = raw.trim_end_matches('/');
    if base.is_empty()
        || base.chars().count() > MAX_BASE_URL_CHARS
        || base.chars().any(|c| c.is_whitespace() || (c as u32) < 32)
    {
        return String::new();
    }
    let Ok(url) = reqwest::Url::parse(base) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return String::new();
    }
    base.to_owned()
}

fn strip_adapter(value: &str) -> &str {
    value
        .strip_prefix("openai/")
        .or_else(|| value.strip_prefix("anthropic/"))
        .unwrap_or(value)
}

fn declared_surface(values: &[Option<&Value>]) -> Option<&'static str> {
    for value in values {
        let value = text(*value).to_ascii_lowercase();
        match value.as_str() {
            "openai/responses" | "openai/chat" | "anthropic" => {
                return Some(match value.as_str() {
                    "anthropic" => "anthropic",
                    "openai/chat" => "openai/chat",
                    _ => "openai/responses",
                });
            }
            "responses" | "response" | "openai_responses" => return Some("openai/responses"),
            "chat" | "chat_completions" | "completions" | "openai_chat" => {
                return Some("openai/chat");
            }
            "messages" | "anthropic_messages" => return Some("anthropic"),
            _ => {}
        }
    }
    None
}

fn surface_from_values(values: &[Option<&Value>]) -> &'static str {
    declared_surface(values).unwrap_or("openai/responses")
}

fn model_tokens(model: &str) -> Vec<String> {
    let lower = model.trim().to_ascii_lowercase();
    let raw = lower.strip_prefix("openai/").unwrap_or(&lower);
    raw.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn infer_fallback_surface(model: &str) -> &'static str {
    let tokens = model_tokens(model);
    if tokens
        .iter()
        .any(|token| matches!(token.as_str(), "claude" | "anthropic"))
    {
        return "anthropic";
    }
    if tokens.first().is_some_and(|token| token == "gpt")
        && !tokens
            .iter()
            .any(|token| matches!(token.as_str(), "image" | "imagen" | "dall" | "dalle"))
    {
        "openai/responses"
    } else {
        "openai/chat"
    }
}

fn litellm_model(model: &str, surface: &str) -> String {
    let model = model.trim();
    if model.is_empty() {
        return String::new();
    }
    if model.starts_with("openai/") || model.starts_with("anthropic/") {
        return model.to_owned();
    }
    format!(
        "{}/{model}",
        if surface == "anthropic" {
            "anthropic"
        } else {
            "openai"
        }
    )
}

fn key_records(source: &Value, fallback_name: &str) -> Vec<(String, String)> {
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut append = |name: String, raw: Option<&Value>| {
        let secret = usable_secret(raw);
        let name = if name.is_empty() {
            fallback_name.to_owned()
        } else {
            name
        };
        if !secret.is_empty() && seen.insert(name.clone()) {
            records.push((name, secret));
        }
    };
    if let Some(raw_keys) = first_truthy(source, &["api_keys", "apiKeys", "api-keys"]) {
        if let Some(entries) = raw_keys.as_array() {
            for (index, item) in entries.iter().enumerate() {
                if let Some(item) = item.as_object() {
                    let name = label(item.get("name"), MAX_LABEL_CHARS);
                    let name = if name.is_empty() {
                        format!("key-{}", index + 1)
                    } else {
                        name
                    };
                    let raw = ["value", "api_key", "apiKey", "api-key", "key", "token"]
                        .iter()
                        .filter_map(|key| item.get(*key))
                        .find(|value| truthy(value));
                    append(name, raw);
                } else {
                    append(format!("key-{}", index + 1), Some(item));
                }
            }
        } else if let Some(entries) = raw_keys.as_object() {
            for (name, value) in entries {
                append(
                    label(Some(&Value::String(name.clone())), MAX_LABEL_CHARS),
                    Some(value),
                );
            }
        }
    }
    for key in ["api_key", "apiKey", "api-key", "key", "token"] {
        append(fallback_name.to_owned(), source.get(key));
    }
    records
}

fn model_records(value: Option<&Value>) -> Vec<Value> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::String(value) => value
            .replace('\n', ",")
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| json!({"model":item}))
            .collect(),
        Value::Object(object) => {
            if MODEL_NAME_KEYS.iter().any(|key| object.contains_key(*key))
                || object.contains_key("model_name")
            {
                return vec![value.clone()];
            }
            let mut records = Vec::new();
            for (name, nested) in object {
                match nested {
                    Value::Object(nested) => {
                        let mut nested = nested.clone();
                        nested
                            .entry("name".to_owned())
                            .or_insert_with(|| name.clone().into());
                        records.push(Value::Object(nested));
                    }
                    Value::String(model) => {
                        records.push(json!({"name":name,"model":model}));
                    }
                    Value::Bool(true) => {
                        records.push(json!({"name":name,"model":name}));
                    }
                    _ => {}
                }
            }
            records
        }
        Value::Array(values) => values
            .iter()
            .flat_map(|item| model_records(Some(item)))
            .collect(),
        _ => Vec::new(),
    }
}

struct Quota {
    providers: usize,
    models: usize,
    api_keys: usize,
}

impl Quota {
    fn provider(&mut self) -> ImportResult<()> {
        if self.providers >= MAX_PROVIDERS {
            return Err(E_TOO_MANY);
        }
        self.providers += 1;
        Ok(())
    }
    fn model(&mut self) -> ImportResult<()> {
        if self.models >= MAX_MODELS {
            return Err(E_TOO_MANY);
        }
        self.models += 1;
        Ok(())
    }
    fn key(&mut self) -> ImportResult<()> {
        if self.api_keys >= MAX_API_KEYS {
            return Err(E_TOO_MANY_KEYS);
        }
        self.api_keys += 1;
        Ok(())
    }
}

struct ProviderDraft {
    name: String,
    api_base: String,
    enabled: bool,
    api_keys: Vec<(String, String)>,
    models: Vec<Value>,
}

impl ProviderDraft {
    fn add_key(
        &mut self,
        quota: &mut Quota,
        name: String,
        raw: Option<&Value>,
    ) -> ImportResult<String> {
        let secret = usable_secret(raw);
        if secret.is_empty() {
            return Ok(String::new());
        }
        let desired = if name.is_empty() {
            "default".to_owned()
        } else {
            name
        };
        if let Some((name, _)) = self
            .api_keys
            .iter()
            .find(|(name, value)| name == &desired && value == &secret)
        {
            return Ok(name.clone());
        }
        let mut key_name = desired.clone();
        let mut suffix = 2;
        while self.api_keys.iter().any(|(name, _)| name == &key_name) {
            key_name = format!("{desired}-{suffix}");
            suffix += 1;
        }
        quota.key()?;
        self.api_keys.push((key_name.clone(), secret));
        Ok(key_name)
    }
    fn preferred_key(&self) -> Option<&(String, String)> {
        self.api_keys
            .iter()
            .find(|(name, _)| name == "default")
            .or_else(|| self.api_keys.first())
    }
    fn as_editor(&self) -> Option<Value> {
        if self.name.is_empty() || self.api_base.is_empty() || self.api_keys.is_empty() {
            return None;
        }
        let primary = self
            .preferred_key()
            .map(|(_, value)| value.as_str())
            .unwrap_or("");
        Some(json!({
            "name": self.name,
            "enabled": self.enabled,
            "api_base": self.api_base,
            "api_key": primary,
            "api_keys": self.api_keys.iter().map(|(name, value)| json!({"name":name,"value":value})).collect::<Vec<_>>(),
            "models": self.models,
            "extra": {},
        }))
    }
}

struct Drafts {
    items: Vec<ProviderDraft>,
    by_identity: HashMap<(String, String), usize>,
    used_names: HashSet<String>,
    quota: Quota,
    skipped: usize,
}

impl Drafts {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            by_identity: HashMap::new(),
            used_names: HashSet::new(),
            quota: Quota {
                providers: 0,
                models: 0,
                api_keys: 0,
            },
            skipped: 0,
        }
    }
    fn provider(
        &mut self,
        name: Option<&Value>,
        api_base: Option<&Value>,
        enabled: bool,
    ) -> ImportResult<Option<usize>> {
        let normalized_name = label(name, MAX_LABEL_CHARS);
        let normalized_base = valid_base_url(api_base);
        if normalized_name.is_empty() || normalized_base.is_empty() {
            self.skipped += 1;
            return Ok(None);
        }
        let identity = (normalized_name.clone(), normalized_base.clone());
        if let Some(&index) = self.by_identity.get(&identity) {
            self.items[index].enabled &= enabled;
            return Ok(Some(index));
        }
        let mut final_name = normalized_name.clone();
        let mut suffix = 2;
        while self.used_names.contains(&final_name) {
            final_name = format!("{normalized_name}-{suffix}");
            suffix += 1;
        }
        self.quota.provider()?;
        let index = self.items.len();
        self.items.push(ProviderDraft {
            name: final_name.clone(),
            api_base: normalized_base,
            enabled,
            api_keys: Vec::new(),
            models: Vec::new(),
        });
        self.used_names.insert(final_name);
        self.by_identity.insert(identity, index);
        Ok(Some(index))
    }
    fn add_key_records(&mut self, index: usize, source: &Value) -> ImportResult<()> {
        let records = key_records(source, "default");
        for (name, value) in records {
            let value = Value::String(value);
            self.items[index].add_key(&mut self.quota, name, Some(&value))?;
        }
        Ok(())
    }
    fn add_model(
        &mut self,
        index: usize,
        source: &Value,
        default_model: &str,
        default_surface: &str,
        provider_enabled: Option<bool>,
    ) -> ImportResult<()> {
        let source_model = first_text(source, MODEL_NAME_KEYS);
        let source_model = if source_model.is_empty() {
            default_model.to_owned()
        } else {
            source_model
        };
        let public_model = first_text(
            source,
            &[
                "model_name",
                "modelName",
                "model-name",
                "name",
                "alias",
                "id",
                "model",
                "model_id",
            ],
        );
        let public_model = if public_model.is_empty() {
            strip_adapter(&source_model).to_owned()
        } else {
            public_model
        };
        if source_model.is_empty() {
            return Ok(());
        }
        let mut surface = declared_surface(&[
            source.get("upstream_url_surface"),
            source.get("wire_api"),
            source.get("provider_type"),
        ])
        .or_else(|| {
            let value = Value::String(default_surface.to_owned());
            declared_surface(&[Some(&value)])
        })
        .unwrap_or_else(|| infer_fallback_surface(&source_model));
        if source_model.starts_with("anthropic/") {
            surface = "anthropic";
        }
        let litellm = litellm_model(&source_model, surface);
        if public_model.is_empty() || litellm.is_empty() {
            return Ok(());
        }
        let model_key = ["api_key", "apiKey", "api-key", "key", "token"]
            .iter()
            .map(|key| usable_secret(source.get(*key)))
            .find(|secret| !secret.is_empty())
            .unwrap_or_default();
        let mut key_name = String::new();
        if !model_key.is_empty() {
            let requested = first_text(source, &["api_key_name", "key_name"]);
            let requested = if requested.is_empty() {
                public_model.clone()
            } else {
                requested
            };
            let value = Value::String(model_key.clone());
            key_name = self.items[index].add_key(&mut self.quota, requested, Some(&value))?;
        }
        let (preferred_name, preferred_value) = match self.items[index].preferred_key() {
            Some((name, value)) => (name.clone(), value.clone()),
            None => (String::new(), String::new()),
        };
        let mut model_key = model_key;
        if key_name.is_empty() && !preferred_name.is_empty() {
            key_name = preferred_name;
            model_key = preferred_value;
        }
        if key_name.is_empty() || model_key.is_empty() {
            return Ok(());
        }
        let enabled_value = source
            .get("x-young-router-model-enabled")
            .or_else(|| source.get("model_enabled"))
            .or_else(|| source.get("enabled"));
        let model_enabled = boolean(enabled_value, true);
        let provider_enabled = provider_enabled.unwrap_or(self.items[index].enabled);
        let effective_enabled = provider_enabled && model_enabled;
        let mut model_base = valid_base_url(
            BASE_URL_KEYS
                .iter()
                .find_map(|key| source.get(*key))
                .filter(|value| truthy(value)),
        );
        if model_base == self.items[index].api_base {
            model_base.clear();
        }
        let order = python_order(source.get("order").unwrap_or(&json!(1)));
        let ssl_present = source.get("ssl_verify").is_some();
        let ssl_value = python_str_lower(source.get("ssl_verify"));
        let image_present = source
            .get("supports_responses_image_generation_tool")
            .is_some();
        let image = boolean(
            source.get("supports_responses_image_generation_tool"),
            false,
        );
        self.quota.model()?;
        let mut model = json!({
            "enabled": effective_enabled,
            "model_enabled": model_enabled,
            "provider": self.items[index].name,
            "model_name": public_model,
            "litellm_model": litellm,
            "api_base": model_base,
            "api_key": model_key,
            "api_key_name": key_name,
            "order": order,
            "ssl_verify": if ssl_present { ssl_value } else { String::new() },
            "ssl_verify_present": ssl_present,
            "deployment_id": "",
            "supports_responses_image_generation_tool": image,
            "supports_responses_image_generation_tool_present": image_present,
            "upstream_url_surface": surface,
            "entry_extra": {},
            "litellm_extra": {},
            "model_info_extra": crate::model_capabilities::web_search_capability_extra(source),
        });
        if source.get("order").is_none() {
            model["order"] = "1".into();
        }
        self.items[index].models.push(model);
        Ok(())
    }
    fn result(mut self) -> ImportResult<Value> {
        let mut providers = Vec::new();
        for item in &self.items {
            if let Some(provider) = item.as_editor() {
                providers.push(provider);
            } else {
                self.skipped += 1;
            }
        }
        let model_count: usize = providers
            .iter()
            .map(|provider| provider["models"].as_array().map_or(0, Vec::len))
            .sum();
        if providers.len() > MAX_PROVIDERS || model_count > MAX_MODELS {
            return Err(E_TOO_MANY);
        }
        Ok(json!({
            "providers": providers,
            "source": "file",
            "summary": {"providers": providers.len(), "models": model_count, "skipped": self.skipped},
        }))
    }
}

fn python_str_lower(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::Null) => "none".into(),
        Some(Value::Bool(true)) => "true".into(),
        Some(Value::Bool(false)) => "false".into(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(value)) => value.to_ascii_lowercase(),
        Some(other) => other.to_string().to_ascii_lowercase(),
    }
}

fn python_order(value: &Value) -> String {
    match value {
        Value::Null => "1".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        Value::String(value) => value.clone(),
        other => other.to_string(),
    }
}

fn import_codex_data(parsed: &Value, openai_auth_key: &str) -> ImportResult<Drafts> {
    let mut drafts = Drafts::new();
    let selected_provider = first_text(parsed, &["model_provider"]);
    let selected_model = first_text(parsed, &["model"]);
    let openai_base = parsed
        .get("openai_base_url")
        .cloned()
        .unwrap_or(Value::Null);
    if (selected_provider.is_empty() || selected_provider == "openai") && truthy(&openai_base) {
        let key = if !openai_auth_key.is_empty() {
            openai_auth_key.to_owned()
        } else {
            usable_secret(parsed.get("openai_api_key"))
        };
        let key = Value::String(key);
        if let Some(index) = drafts.provider(Some(&json!("openai")), Some(&openai_base), true)? {
            drafts.items[index].add_key(&mut drafts.quota, "default".into(), Some(&key))?;
            if !selected_model.is_empty() {
                drafts.add_model(
                    index,
                    &json!({"model":selected_model}),
                    &selected_model,
                    "",
                    None,
                )?;
            }
        }
    }
    for (identifier, raw_provider) in mapping(parsed.get("model_providers")) {
        let source = raw_provider.as_object().cloned().unwrap_or_default();
        let raw_name = label(source.get("name"), MAX_LABEL_CHARS);
        let provider_name = if raw_name.is_empty() {
            label(Some(&Value::String(identifier.clone())), MAX_LABEL_CHARS)
        } else {
            raw_name
        };
        let Some(index) = drafts.provider(
            Some(&Value::String(provider_name)),
            source.get("base_url").or_else(|| source.get("api_base")),
            true,
        )?
        else {
            continue;
        };
        let source_value = Value::Object(source.clone());
        drafts.add_key_records(index, &source_value)?;
        if !openai_auth_key.is_empty()
            && identifier == selected_provider
            && boolean(source.get("requires_openai_auth"), false)
        {
            let key = Value::String(openai_auth_key.to_owned());
            drafts.items[index].add_key(&mut drafts.quota, "default".into(), Some(&key))?;
        }
        let mut models = model_records(source.get("models"));
        if models.is_empty() && !first_text(&source_value, &["model"]).is_empty() {
            models = model_records(source.get("model"));
        }
        if identifier == selected_provider && !selected_model.is_empty() {
            models.push(json!({"model":selected_model}));
        }
        let surface = surface_from_values(&[source.get("wire_api"), source.get("provider_type")]);
        for model in models {
            drafts.add_model(index, &model, "", surface, None)?;
        }
    }
    Ok(drafts)
}

fn import_cliproxyapi(data: &Value) -> ImportResult<Option<Drafts>> {
    let compatibility = data.get("openai-compatibility");
    let codex_keys = data.get("codex-api-key");
    if !compatibility.is_some_and(Value::is_array) && !codex_keys.is_some_and(Value::is_array) {
        return Ok(None);
    }
    let mut drafts = Drafts::new();
    let force_prefix = boolean(data.get("force-model-prefix"), false);
    for (position, raw_provider) in items(compatibility).iter().enumerate() {
        let source = mapping(Some(raw_provider));
        let source_value = Value::Object(source.clone());
        let name = first_text(&source_value, &["name"]);
        let name = if name.is_empty() {
            format!("openai-compatible-{}", position + 1)
        } else {
            name
        };
        let Some(index) = drafts.provider(
            Some(&Value::String(name)),
            source.get("base-url"),
            !boolean(source.get("disabled"), false),
        )?
        else {
            continue;
        };
        for (key_index, raw_key) in items(source.get("api-key-entries")).iter().enumerate() {
            let key = mapping(Some(raw_key));
            let value = key.get("api-key").cloned().unwrap_or(Value::Null);
            drafts.items[index].add_key(
                &mut drafts.quota,
                format!("key-{}", key_index + 1),
                Some(&value),
            )?;
        }
        let prefix = label(source.get("prefix"), MAX_LABEL_CHARS);
        for raw_model in items(source.get("models")) {
            let model = mapping(Some(raw_model));
            let raw_model = model.get("name").cloned().unwrap_or(Value::Null);
            let upstream = label(Some(&raw_model), MAX_LABEL_CHARS);
            if upstream.is_empty() {
                continue;
            }
            let alias = label(model.get("alias"), MAX_LABEL_CHARS);
            let public = if alias.is_empty() {
                upstream.clone()
            } else {
                alias
            };
            let public = if force_prefix && !prefix.is_empty() {
                format!("{prefix}/{public}")
            } else {
                public
            };
            drafts.add_model(
                index,
                &json!({"litellm_model":upstream,"model_name":public}),
                "",
                "openai/chat",
                None,
            )?;
        }
    }
    for (position, raw_key) in items(codex_keys).iter().enumerate() {
        let source = mapping(Some(raw_key));
        let prefix = first_text(&Value::Object(source.clone()), &["prefix"]);
        let name = format!(
            "cliproxy-codex-{}",
            if prefix.is_empty() {
                (position + 1).to_string()
            } else {
                prefix.clone()
            }
        );
        let Some(index) = drafts.provider(
            Some(&Value::String(name)),
            source.get("base-url"),
            !boolean(source.get("disabled"), false),
        )?
        else {
            continue;
        };
        let key = source.get("api-key").cloned().unwrap_or(Value::Null);
        drafts.items[index].add_key(&mut drafts.quota, "default".into(), Some(&key))?;
        for raw_model in items(source.get("models")) {
            let model = mapping(Some(raw_model));
            let upstream = label(model.get("name"), MAX_LABEL_CHARS);
            if upstream.is_empty() {
                continue;
            }
            let alias = label(model.get("alias"), MAX_LABEL_CHARS);
            let public = if alias.is_empty() {
                upstream.clone()
            } else {
                alias
            };
            let public = if force_prefix && !prefix.is_empty() {
                format!("{prefix}/{public}")
            } else {
                public
            };
            drafts.add_model(
                index,
                &json!({"litellm_model":upstream,"model_name":public}),
                "",
                "openai/responses",
                None,
            )?;
        }
    }
    Ok(Some(drafts))
}

fn import_litellm(data: &Value) -> ImportResult<Option<Drafts>> {
    let raw_providers = data.get("providers");
    let raw_models = data.get("model_list");
    let has_litellm_models = items(raw_models).iter().any(|item| {
        item.as_object().is_some_and(|item| {
            item.contains_key("litellm_params") || item.contains_key("model_info")
        })
    });
    if !raw_providers.is_some_and(Value::is_object) && !has_litellm_models {
        return Ok(None);
    }
    let mut drafts = Drafts::new();
    let mut by_source_name = HashMap::<String, usize>::new();
    if let Some(providers) = raw_providers.and_then(Value::as_object) {
        for (name, raw_provider) in providers {
            let provider_data = raw_provider.as_object().cloned().unwrap_or_default();
            let provider_value = Value::Object(provider_data.clone());
            let base = BASE_URL_KEYS
                .iter()
                .find_map(|key| provider_data.get(*key))
                .map(|value| label(Some(value), MAX_LABEL_CHARS).into())
                .unwrap_or(Value::Null);
            let Some(index) = drafts.provider(
                Some(&Value::String(name.clone())),
                Some(&base),
                boolean(provider_data.get("enabled"), true),
            )?
            else {
                continue;
            };
            by_source_name.insert(
                label(Some(&Value::String(name.clone())), MAX_LABEL_CHARS),
                index,
            );
            drafts.add_key_records(index, &provider_value)?;
            let model_source = first_truthy(
                &provider_value,
                &["models", "modelList", "available_models", "availableModels"],
            );
            let surface = surface_from_values(&[
                provider_data.get("wire_api"),
                provider_data.get("provider_type"),
            ]);
            for model in model_records(model_source) {
                drafts.add_model(index, &model, "", surface, None)?;
            }
        }
    }
    for raw_entry in items(raw_models) {
        let entry = raw_entry.as_object().cloned().unwrap_or_default();
        let params = mapping(entry.get("litellm_params"));
        let info = mapping(entry.get("model_info"));
        let info_value = Value::Object(info.clone());
        let provider_name = first_text(&info_value, &["provider"]);
        let model_base_raw = BASE_URL_KEYS
            .iter()
            .find_map(|key| params.get(*key))
            .map(|value| label(Some(value), MAX_LABEL_CHARS).into())
            .unwrap_or(Value::Null);
        let map_key = if provider_name.is_empty() {
            "imported".to_owned()
        } else {
            provider_name
        };
        let index = if let Some(&index) = by_source_name.get(&map_key) {
            index
        } else {
            let Some(index) = drafts.provider(
                Some(&Value::String(map_key.clone())),
                Some(&model_base_raw),
                true,
            )?
            else {
                continue;
            };
            by_source_name.insert(map_key, index);
            index
        };
        let model_key = usable_secret(params.get("api_key"));
        if !model_key.is_empty() {
            let info_name = first_text(&info_value, &["api_key_name"]);
            let entry_name = label(entry.get("model_name"), MAX_LABEL_CHARS);
            let key_name = if !info_name.is_empty() {
                info_name
            } else if !entry_name.is_empty() {
                entry_name
            } else {
                "default".into()
            };
            let value = Value::String(model_key.clone());
            drafts.items[index].add_key(&mut drafts.quota, key_name, Some(&value))?;
        }
        let mut model_source = Map::new();
        model_source.insert(
            "model_name".into(),
            entry.get("model_name").cloned().unwrap_or(Value::Null),
        );
        model_source.insert(
            "litellm_model".into(),
            params.get("model").cloned().unwrap_or(Value::Null),
        );
        model_source.insert("api_base".into(), model_base_raw);
        model_source.insert("api_key".into(), Value::String(model_key));
        model_source.insert(
            "api_key_name".into(),
            info.get("api_key_name").cloned().unwrap_or(Value::Null),
        );
        model_source.insert(
            "order".into(),
            params.get("order").cloned().unwrap_or(json!(1)),
        );
        model_source.insert(
            "upstream_url_surface".into(),
            info.get("upstream_url_surface")
                .cloned()
                .unwrap_or(Value::Null),
        );
        model_source.insert("model_info".into(), Value::Object(info.clone()));
        model_source.insert(
            "x-young-router-model-enabled".into(),
            info.get("x-young-router-model-enabled")
                .cloned()
                .unwrap_or(Value::Bool(true)),
        );
        if let Some(value) = params.get("ssl_verify") {
            model_source.insert("ssl_verify".into(), value.clone());
        }
        if let Some(value) = info.get("supports_responses_image_generation_tool") {
            model_source.insert(
                "supports_responses_image_generation_tool".into(),
                value.clone(),
            );
        }
        for key in [
            "supports_responses_web_search",
            "supports_web_search",
            "supports_responses_compaction",
            "supports_compaction",
        ] {
            if let Some(value) = info.get(key) {
                model_source.insert(key.into(), value.clone());
            }
        }
        drafts.add_model(index, &Value::Object(model_source), "", "", None)?;
    }
    Ok(Some(drafts))
}

fn generic_candidates(data: &Value) -> Vec<(String, Value)> {
    let mut candidates = Vec::new();
    if !first_text(data, BASE_URL_KEYS).is_empty() {
        let name = first_text(data, PROVIDER_NAME_KEYS);
        candidates.push((
            if name.is_empty() {
                "imported".into()
            } else {
                name
            },
            data.clone(),
        ));
    }
    if let Some(providers) = data.get("providers").and_then(Value::as_array) {
        for (index, item) in providers.iter().enumerate() {
            if item.is_object() {
                let name = first_text(item, PROVIDER_NAME_KEYS);
                candidates.push((
                    if name.is_empty() {
                        format!("imported-{}", index + 1)
                    } else {
                        name
                    },
                    item.clone(),
                ));
            }
        }
    }
    for container_name in ["data", "channels", "accounts", "endpoints"] {
        let raw = data.get(container_name);
        let list = match raw {
            Some(Value::Object(entries)) => entries
                .iter()
                .filter_map(|(name, value)| {
                    let object = value.as_object()?;
                    let mut entry = object.clone();
                    let existing = first_text(&Value::Object(object.clone()), PROVIDER_NAME_KEYS);
                    entry.insert(
                        "name".into(),
                        Value::String(if existing.is_empty() {
                            name.clone()
                        } else {
                            existing
                        }),
                    );
                    Some(Value::Object(entry))
                })
                .collect::<Vec<_>>(),
            Some(Value::Array(entries)) => entries.clone(),
            _ => Vec::new(),
        };
        for (index, item) in list.iter().enumerate() {
            if item.is_object() && !first_text(item, BASE_URL_KEYS).is_empty() {
                let name = first_text(item, PROVIDER_NAME_KEYS);
                candidates.push((
                    if name.is_empty() {
                        format!("{container_name}-{}", index + 1)
                    } else {
                        name
                    },
                    item.clone(),
                ));
            }
        }
    }
    candidates
}

fn import_generic(data: &Value) -> ImportResult<Drafts> {
    let mut drafts = Drafts::new();
    for (fallback_name, source) in generic_candidates(data) {
        let base = BASE_URL_KEYS
            .iter()
            .find_map(|key| source.get(*key))
            .map(|value| label(Some(value), MAX_LABEL_CHARS).into())
            .unwrap_or(Value::Null);
        let Some(index) = drafts.provider(
            Some(&Value::String(fallback_name)),
            Some(&base),
            boolean(source.get("enabled"), true),
        )?
        else {
            continue;
        };
        drafts.add_key_records(index, &source)?;
        let model_source = first_truthy(
            &source,
            &["models", "modelList", "available_models", "availableModels"],
        )
        .or_else(|| source.get("model_list").filter(|value| !value.is_null()))
        .or_else(|| first_truthy(&source, &["model", "model_name"]));
        let surface = declared_surface(&[source.get("wire_api"), source.get("provider_type")]);
        for model in model_records(model_source) {
            drafts.add_model(index, &model, "", surface.unwrap_or(""), None)?;
        }
    }
    Ok(drafts)
}

fn cc_switch_settings(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(object)) => object.clone(),
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        _ => Map::new(),
    }
}

fn add_unique_models(
    drafts: &mut Drafts,
    index: usize,
    models: impl IntoIterator<Item = String>,
    surface: &str,
) -> ImportResult<()> {
    let mut seen: HashSet<String> = drafts.items[index]
        .models
        .iter()
        .filter_map(|model| {
            let name = label(model.get("model_name"), MAX_LABEL_CHARS);
            (!name.is_empty()).then_some(name)
        })
        .collect();
    for value in models {
        let model = label(Some(&Value::String(value)), MAX_LABEL_CHARS);
        if model.is_empty() || !seen.insert(model.clone()) {
            continue;
        }
        let enabled = drafts.items[index].enabled;
        drafts.add_model(
            index,
            &json!({"litellm_model":model,"model_name":model,"upstream_url_surface":surface}),
            "",
            surface,
            Some(enabled),
        )?;
    }
    Ok(())
}

fn add_cc_switch_provider(
    drafts: &mut Drafts,
    app_type: &str,
    name: Option<&Value>,
    raw_settings: Option<&Value>,
) -> ImportResult<()> {
    let settings = cc_switch_settings(raw_settings);
    if settings.is_empty() {
        drafts.skipped += 1;
        return Ok(());
    }
    let name = label(name, MAX_LABEL_CHARS);
    let name = if name.is_empty() {
        format!("cc-switch-{app_type}")
    } else {
        name
    };
    let settings = Value::Object(settings);
    match app_type {
        "codex" => {
            let config_text = text(settings.get("config"));
            let parsed = toml::from_str::<toml::Value>(&config_text).ok();
            let Some(config) = parsed else {
                drafts.skipped += 1;
                return Ok(());
            };
            let config = serde_json::to_value(config).unwrap_or(Value::Null);
            let selected_provider = first_text(&config, &["model_provider"]);
            let provider_config = config
                .get("model_providers")
                .and_then(|providers| providers.get(&selected_provider))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let base = {
                let direct = BASE_URL_KEYS
                    .iter()
                    .filter(|key| **key == "base_url" || **key == "api_base")
                    .find_map(|key| provider_config.get(*key))
                    .cloned();
                direct.or_else(|| {
                    config
                        .get("base_url")
                        .or_else(|| config.get("openai_base_url"))
                        .cloned()
                })
            };
            let Some(index) = drafts.provider(Some(&Value::String(name)), base.as_ref(), true)?
            else {
                return Ok(());
            };
            let auth = mapping(settings.get("auth"));
            let key = auth.get("OPENAI_API_KEY").cloned().unwrap_or(Value::Null);
            drafts.items[index].add_key(&mut drafts.quota, "default".into(), Some(&key))?;
            drafts.add_key_records(index, &provider_config)?;
            let surface =
                surface_from_values(&[provider_config.get("wire_api"), Some(&json!("responses"))]);
            let mut models: Vec<String> = items(
                settings
                    .get("modelCatalog")
                    .and_then(|catalog| catalog.get("models")),
            )
            .iter()
            .map(|item| label(mapping(Some(item)).get("model"), MAX_LABEL_CHARS))
            .collect();
            let selected_model = first_text(&config, &["model"]);
            if !selected_model.is_empty() {
                models.push(selected_model);
            }
            add_unique_models(drafts, index, models, surface)?;
        }
        "claude" => {
            let env = mapping(settings.get("env"));
            let env_value = Value::Object(env.clone());
            let Some(index) = drafts.provider(
                Some(&Value::String(name)),
                env.get("ANTHROPIC_BASE_URL"),
                true,
            )?
            else {
                return Ok(());
            };
            let key = [
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "OPENROUTER_API_KEY",
                "GOOGLE_API_KEY",
            ]
            .iter()
            .filter_map(|key| env.get(*key))
            .find(|value| truthy(value))
            .cloned()
            .unwrap_or(Value::Null);
            drafts.items[index].add_key(&mut drafts.quota, "default".into(), Some(&key))?;
            let models = [
                "ANTHROPIC_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
            ]
            .iter()
            .map(|key| text(env_value.get(*key)))
            .collect::<Vec<_>>();
            add_unique_models(drafts, index, models, "anthropic")?;
        }
        "openclaw" | "opencode" | "hermes" => {
            let (base, key, raw_models, surface) = match app_type {
                "openclaw" => (
                    settings.get("baseUrl").cloned(),
                    settings.get("apiKey").cloned(),
                    settings.get("models").cloned(),
                    "openai/chat",
                ),
                "opencode" => {
                    let options = mapping(settings.get("options"));
                    (
                        options.get("baseURL").cloned(),
                        options.get("apiKey").cloned(),
                        settings.get("models").cloned(),
                        "openai/chat",
                    )
                }
                _ => (
                    settings.get("base_url").cloned(),
                    settings.get("api_key").cloned(),
                    settings.get("models").cloned(),
                    surface_from_values(&[settings.get("api_mode"), Some(&json!("chat"))]),
                ),
            };
            let Some(index) = drafts.provider(Some(&Value::String(name)), base.as_ref(), true)?
            else {
                return Ok(());
            };
            drafts.items[index].add_key(&mut drafts.quota, "default".into(), key.as_ref())?;
            let models = model_records(raw_models.as_ref())
                .iter()
                .map(|model| first_text(model, &["id", "model", "name"]))
                .collect::<Vec<_>>();
            add_unique_models(drafts, index, models, surface)?;
        }
        _ => drafts.skipped += 1,
    }
    Ok(())
}

fn import_cc_switch_universal(drafts: &mut Drafts, value: Option<&Value>) -> ImportResult<()> {
    let parsed = serde_json::from_str::<Value>(&text(value));
    let Ok(Value::Object(providers)) = parsed else {
        drafts.skipped += 1;
        return Ok(());
    };
    for (identifier, raw_provider) in providers {
        let source = mapping(Some(&raw_provider));
        let name = source
            .get("name")
            .filter(|value| truthy(value))
            .cloned()
            .unwrap_or_else(|| Value::String(identifier));
        let Some(index) = drafts.provider(Some(&name), source.get("baseUrl"), true)? else {
            continue;
        };
        drafts.items[index].add_key(&mut drafts.quota, "default".into(), source.get("apiKey"))?;
        let apps = mapping(source.get("apps"));
        let models = mapping(source.get("models"));
        if boolean(apps.get("codex"), false) {
            let codex = mapping(models.get("codex"));
            add_unique_models(
                drafts,
                index,
                [text(codex.get("model"))],
                "openai/responses",
            )?;
        }
        if boolean(apps.get("claude"), false) {
            let claude = mapping(models.get("claude"));
            let names = ["model", "haikuModel", "sonnetModel", "opusModel"]
                .iter()
                .map(|key| text(claude.get(*key)))
                .collect::<Vec<_>>();
            add_unique_models(drafts, index, names, "anthropic")?;
        }
    }
    Ok(())
}

fn split_sql_statements(text: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut index = 0;
    let mut quoted = false;
    while index < bytes.len() {
        if bytes[index] == b'\'' {
            if quoted && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                index += 2;
                continue;
            }
            quoted = !quoted;
        } else if bytes[index] == b';' && !quoted {
            let statement = text[start..index].trim();
            if !statement.is_empty() {
                statements.push(statement.to_owned());
            }
            start = index + 1;
        }
        index += 1;
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        statements.push(tail.to_owned());
    }
    statements
}

fn split_sql_csv(text: &str) -> Vec<String> {
    let mut values = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut index = 0;
    let mut quoted = false;
    while index < bytes.len() {
        if bytes[index] == b'\'' {
            if quoted && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                index += 2;
                continue;
            }
            quoted = !quoted;
        } else if bytes[index] == b',' && !quoted {
            values.push(text[start..index].trim().to_owned());
            start = index + 1;
        }
        index += 1;
    }
    values.push(text[start..].trim().to_owned());
    values
}

fn sql_literal(value: &str) -> Option<String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("NULL") {
        return None;
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return Some(value[1..value.len() - 1].replace("''", "'"));
    }
    let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
    if !unsigned.is_empty() {
        let mut parts = unsigned.split('.');
        let whole = parts.next().unwrap_or_default();
        let fraction = parts.next();
        if parts.next().is_none()
            && whole.chars().all(|c| c.is_ascii_digit())
            && fraction.is_none_or(|f| f.chars().all(|c| c.is_ascii_digit()))
            && (!whole.is_empty() || fraction.is_some_and(|f| !f.is_empty()))
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

fn take_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = strip_prefix_ci(text, word)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn parse_insert(
    statement: &str,
) -> Option<(String, std::collections::BTreeMap<String, Option<String>>)> {
    let mut rest = take_word(statement.trim(), "INSERT")?;
    if let Some(after) = strip_prefix_ci(rest, "OR") {
        if after.starts_with(char::is_whitespace) {
            rest = take_word(after.trim_start(), "REPLACE")?;
        }
    }
    rest = take_word(rest, "INTO")?;
    let table_end = rest
        .find(|c: char| c.is_whitespace() || c == '(')
        .unwrap_or(rest.len());
    let table = rest[..table_end]
        .trim_matches(['"', '`', '[', ']'])
        .to_ascii_lowercase();
    if table != "providers" && table != "settings" {
        return None;
    }
    rest = rest[table_end..].trim_start();
    if !rest.starts_with('(') {
        return None;
    }
    let close = rest.find(')')?;
    let columns = split_sql_csv(&rest[1..close])
        .into_iter()
        .map(|column| column.trim_matches(['"', '`', '[', ']']).to_owned())
        .collect::<Vec<_>>();
    rest = take_word(rest[close + 1..].trim_start(), "VALUES")?;
    if !rest.starts_with('(') || !rest.ends_with(')') {
        return None;
    }
    let values = split_sql_csv(&rest[1..rest.len() - 1]);
    if columns.len() != values.len() {
        return None;
    }
    let row = columns
        .into_iter()
        .zip(values)
        .map(|(column, value)| (column, sql_literal(&value)))
        .collect();
    Some((table, row))
}

fn import_cc_switch_sql(text: &str) -> ImportResult<Drafts> {
    let stripped = text.trim_start_matches('\u{feff}');
    if !stripped.starts_with("-- CC Switch SQLite 导出") {
        return Err(E_NOT_CC_SWITCH);
    }
    let mut drafts = Drafts::new();
    for statement in split_sql_statements(stripped) {
        let Some((table, row)) = parse_insert(&statement) else {
            continue;
        };
        let string = |name: &str| row.get(name).cloned().flatten();
        if table == "providers" {
            let app_type = label(
                string("app_type")
                    .as_ref()
                    .map(|v| Value::String(v.clone()))
                    .as_ref(),
                MAX_LABEL_CHARS,
            );
            if !matches!(
                app_type.as_str(),
                "claude" | "codex" | "openclaw" | "opencode" | "hermes"
            ) {
                drafts.skipped += 1;
                continue;
            }
            let name = row
                .get("name")
                .and_then(Clone::clone)
                .or_else(|| row.get("id").and_then(Clone::clone));
            let settings = string("settings_config").map(Value::String);
            add_cc_switch_provider(
                &mut drafts,
                &app_type,
                name.as_ref().map(|v| Value::String(v.clone())).as_ref(),
                settings.as_ref(),
            )?;
        } else if row.get("key").and_then(Option::as_deref) == Some("universal_providers") {
            let value = string("value").map(Value::String);
            import_cc_switch_universal(&mut drafts, value.as_ref())?;
        }
    }
    Ok(drafts)
}

fn read_text(path: &Path, max_bytes: usize) -> ImportResult<String> {
    let metadata = fs::metadata(path).map_err(|_| E_UNREADABLE)?;
    if !metadata.is_file() {
        return Err(E_NOT_REGULAR);
    }
    if metadata.len() > max_bytes as u64 {
        return Err(E_TOO_LARGE);
    }
    let bytes = fs::read(path).map_err(|_| E_UNREADABLE)?;
    if bytes.len() > max_bytes {
        return Err(E_TOO_LARGE);
    }
    String::from_utf8(bytes).map_err(|_| E_NOT_UTF8)
}

fn parse_input(path: &Path) -> ImportResult<Value> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "json" | "toml" | "yaml" | "yml") {
        return Err(E_UNSUPPORTED_EXT);
    }
    let raw = read_text(path, INPUT_LIMIT)?;
    let value = match extension.as_str() {
        "json" => serde_json::from_str::<Value>(&raw).map_err(|_| E_FORMAT)?,
        "toml" => {
            let parsed = toml::from_str::<toml::Value>(&raw).map_err(|_| E_FORMAT)?;
            serde_json::to_value(parsed).map_err(|_| E_FORMAT)?
        }
        "yaml" | "yml" => {
            if raw
                .bytes()
                .filter(|byte| *byte == b'*' || *byte == b'&')
                .count()
                > 48
            {
                return Err(E_FORMAT);
            }
            let mut parsed =
                serde_yaml::from_str::<serde_yaml::Value>(&raw).map_err(|_| E_FORMAT)?;
            parsed.apply_merge().map_err(|_| E_FORMAT)?;
            serde_json::to_value(parsed).map_err(|_| E_FORMAT)?
        }
        _ => return Err(E_UNSUPPORTED_EXT),
    };
    if !value.is_object() {
        return Err(E_ROOT_OBJECT);
    }
    Ok(value)
}

pub(crate) fn import_explicit(path: &Path) -> ImportResult<Value> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let drafts = if extension == "sql" {
        import_cc_switch_sql(&read_text(path, SQL_INPUT_LIMIT)?)?
    } else {
        let parsed = parse_input(path)?;
        if parsed.get("model_provider").is_some() || parsed.get("model_providers").is_some() {
            import_codex_data(&parsed, "")?
        } else if let Some(drafts) = import_cliproxyapi(&parsed)? {
            drafts
        } else if let Some(drafts) = import_litellm(&parsed)? {
            drafts
        } else {
            import_generic(&parsed)?
        }
    };
    drafts.result()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        (dir, path)
    }

    #[test]
    fn imports_litellm_yaml_with_two_key_labels_and_capabilities() {
        let (_dir, path) = file(
            "providers.yaml",
            r#"providers:
  primary:
    api_base: https://primary.example.test/v1
    api_keys:
      - {name: alice, value: sk-shared}
      - {name: bob, value: sk-shared}
model_list:
  - model_name: public-chat
    litellm_params: {model: openai/upstream, api_base: https://primary.example.test/v1, api_key: sk-shared, order: 3}
    model_info: {provider: primary, api_key_name: alice, supports_compaction: "true"}
  - model_name: second-chat
    litellm_params: {model: openai/upstream, api_base: https://primary.example.test/v1, api_key: sk-shared, order: 4}
    model_info: {provider: primary, api_key_name: bob}
"#,
        );
        let imported = import_explicit(&path).unwrap();
        let provider = &imported["providers"][0];
        assert_eq!(provider["api_keys"][0]["name"], "alice");
        assert_eq!(provider["api_keys"][1]["name"], "bob");
        assert_eq!(
            provider["models"][0]["model_info_extra"]["supports_responses_compaction"],
            true
        );
        assert_eq!(provider["models"][1]["api_key_name"], "bob");
    }

    #[test]
    fn imports_generic_model_lists_and_infers_surface() {
        let (_dir, path) = file(
            "providers.json",
            r#"{"providerName":"generic","baseUrl":"https://generic.example.test/v1","apiKey":"sk-generic","availableModels":"kimi-k2,claude-sonnet-4","wire_api":"chat"}"#,
        );
        let imported = import_explicit(&path).unwrap();
        assert_eq!(imported["providers"][0]["name"], "generic");
        assert_eq!(
            imported["providers"][0]["models"][0]["upstream_url_surface"],
            "openai/chat"
        );
        assert_eq!(
            imported["providers"][0]["models"][1]["upstream_url_surface"],
            "openai/chat"
        );
    }

    #[test]
    fn imports_codex_toml_without_adjacent_auth() {
        let (_dir, path) = file(
            "config.toml",
            "model_provider = 'openai'\nmodel = 'proxy-model'\nopenai_base_url = 'https://proxy.example/v1'\n",
        );
        let imported = import_explicit(&path).unwrap();
        assert_eq!(imported["providers"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn imports_yaml_merge_anchors_and_rejects_alias_bombs() {
        let (_dir, path) = file(
            "anchored.yaml",
            "shared: &shared\n  base_url: https://anchored.example/v1\n  api_key: sk-anchored\n  models: [anchored-model]\nproviders:\n  anchored:\n    <<: *shared\n",
        );
        let imported = import_explicit(&path).unwrap();
        assert_eq!(imported["providers"][0]["name"], "anchored");
        assert_eq!(
            imported["providers"][0]["models"][0]["litellm_model"],
            "openai/anchored-model"
        );

        let mut bomb_text = String::from("seed: &previous [safe]\n");
        let mut previous = "previous".to_owned();
        for index in 0..6 {
            let aliases = vec![format!("*{previous}"); 10].join(", ");
            let anchor = format!("layer_{index}");
            bomb_text.push_str(&format!("{anchor}: &{anchor} [{aliases}]\n"));
            previous = anchor;
        }
        let (_dir, bomb) = file("bomb.yaml", &bomb_text);
        assert_eq!(import_explicit(&bomb).unwrap_err(), E_FORMAT);
    }

    #[test]
    fn imports_cc_switch_sql_provider() {
        let (_dir, path) = file(
            "switch.sql",
            "-- CC Switch SQLite 导出\nATTACH DATABASE '/tmp/not-created.db' AS ignored;\nINSERT INTO \"providers\" (\"id\",\"app_type\",\"name\",\"settings_config\") VALUES ('p1','claude','SQL Claude','{\"env\":{\"ANTHROPIC_BASE_URL\":\"https://claude.example/v1\",\"ANTHROPIC_AUTH_TOKEN\":\"sk-claude\",\"ANTHROPIC_MODEL\":\"claude-test\"}}');\n",
        );
        let imported = import_explicit(&path).unwrap();
        assert_eq!(imported["providers"][0]["name"], "SQL Claude");
        assert_eq!(
            imported["providers"][0]["models"][0]["litellm_model"],
            "anthropic/claude-test"
        );
    }
}
