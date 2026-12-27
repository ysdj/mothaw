use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

const INPUT_LIMIT: usize = 2 * 1024 * 1024;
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
const MODEL_NAME_KEYS: &[&str] = &[
    "litellm_model",
    "upstream_model",
    "model",
    "id",
    "model_id",
    "modelName",
    "model-name",
];
const E_UNREADABLE: &str = "The selected configuration could not be read.";
const E_NOT_REGULAR: &str = "The selected configuration must be a regular file.";
const E_TOO_LARGE: &str = "The selected configuration is too large to import.";
const E_NOT_UTF8: &str = "The selected configuration must be UTF-8 text.";
const E_FORMAT: &str = "The selected configuration has an unsupported format.";
const E_ROOT_OBJECT: &str = "The selected configuration must contain an object at its root.";
const E_TOO_MANY: &str = "The selected configuration contains too many providers or models.";
const E_TOO_MANY_KEYS: &str = "The selected configuration contains too many API keys.";
const E_CODEX_SYMLINK: &str = "The current Codex configuration must not be a symbolic link.";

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

fn read_regular_file(path: &Path, max_bytes: usize) -> Result<String, &'static str> {
    let metadata = fs::metadata(path).map_err(|_| E_UNREADABLE)?;
    if !metadata.is_file() {
        return Err(E_NOT_REGULAR);
    }
    if metadata.len() > max_bytes as u64 {
        return Err(E_TOO_LARGE);
    }
    let bytes = fs::read(path).map_err(|_| E_NOT_UTF8)?;
    if bytes.len() > max_bytes {
        return Err(E_TOO_LARGE);
    }
    String::from_utf8(bytes).map_err(|_| E_NOT_UTF8)
}

fn read_codex_file(path: &Path) -> Result<String, &'static str> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(E_CODEX_SYMLINK);
    }
    read_regular_file(path, INPUT_LIMIT)
}

fn parse_codex_config(home: &Path) -> Result<Value, &'static str> {
    let raw = read_codex_file(&home.join("config.toml"))?;
    let parsed: toml::Value = toml::from_str(&raw).map_err(|_| E_FORMAT)?;
    serde_json::to_value(parsed).map_err(|_| E_FORMAT)
}

fn parse_claude_settings(home: &Path) -> Result<Value, &'static str> {
    let raw = read_regular_file(&home.join("settings.json"), INPUT_LIMIT)?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| E_FORMAT)?;
    if !parsed.is_object() {
        return Err(E_ROOT_OBJECT);
    }
    Ok(parsed)
}

fn read_codex_openai_key(home: &Path) -> String {
    let Ok(raw) = read_codex_file(&home.join("auth.json")) else {
        return String::new();
    };
    let Ok(auth) = serde_json::from_str::<Value>(&raw) else {
        return String::new();
    };
    usable_secret(auth.get("OPENAI_API_KEY"))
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

fn declared_surface_text(value: &str) -> Option<&'static str> {
    if value.is_empty() {
        return None;
    }
    let value = Value::String(value.to_owned());
    declared_surface(&[Some(&value)])
}

fn surface_from_values(values: &[Option<&Value>]) -> &'static str {
    declared_surface(values).unwrap_or("openai/responses")
}

fn model_tokens(model: &str) -> Vec<String> {
    let lower = model.trim().to_ascii_lowercase();
    let raw = lower
        .strip_prefix("openai/")
        .or_else(|| lower.strip_prefix("anthropic/"))
        .unwrap_or(&lower);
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
        let name = label(Some(&Value::String(name)), MAX_LABEL_CHARS);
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
                    let name = item
                        .get("name")
                        .filter(|value| truthy(value))
                        .map(|value| value.as_str().unwrap_or_default().to_owned())
                        .unwrap_or_else(|| format!("key-{}", index + 1));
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
                append(name.clone(), Some(value));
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

struct Quota {
    providers: usize,
    models: usize,
    api_keys: usize,
}

impl Quota {
    fn provider(&mut self) -> Result<(), &'static str> {
        if self.providers >= MAX_PROVIDERS {
            return Err(E_TOO_MANY);
        }
        self.providers += 1;
        Ok(())
    }

    fn model(&mut self) -> Result<(), &'static str> {
        if self.models >= MAX_MODELS {
            return Err(E_TOO_MANY);
        }
        self.models += 1;
        Ok(())
    }

    fn key(&mut self) -> Result<(), &'static str> {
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
    ) -> Result<String, &'static str> {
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
    ) -> Result<Option<usize>, &'static str> {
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

    fn add_key_records(&mut self, index: usize, source: &Value) -> Result<(), &'static str> {
        for (name, value) in key_records(source, "default") {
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
    ) -> Result<(), &'static str> {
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
        .or_else(|| declared_surface_text(default_surface))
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
            let requested = source
                .get("api_key_name")
                .filter(|value| truthy(value))
                .or_else(|| source.get("key_name").filter(|value| truthy(value)))
                .map(|value| label(Some(value), MAX_LABEL_CHARS))
                .unwrap_or_else(|| public_model.clone());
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

        let model_base_text = first_text(source, BASE_URL_KEYS);
        let model_base_value =
            (!model_base_text.is_empty()).then(|| Value::String(model_base_text));
        let mut model_base = valid_base_url(model_base_value.as_ref());
        if model_base == self.items[index].api_base {
            model_base.clear();
        }

        let order_value = source.get("order").cloned().unwrap_or_else(|| json!(1));
        let order = python_order(&order_value);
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
        let model = json!({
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
        self.items[index].models.push(model);
        Ok(())
    }

    fn result(mut self, source: &str) -> Result<Value, &'static str> {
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
            "source": source,
            "summary": {
                "providers": providers.len(),
                "models": model_count,
                "skipped": self.skipped,
            },
        }))
    }
}

fn add_unique_models(
    drafts: &mut Drafts,
    index: usize,
    models: impl IntoIterator<Item = String>,
    surface: &str,
) -> Result<(), &'static str> {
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
            &json!({
                "litellm_model": model,
                "model_name": model,
                "upstream_url_surface": surface,
            }),
            "",
            surface,
            Some(enabled),
        )?;
    }
    Ok(())
}

fn import_codex_data(parsed: &Value, openai_auth_key: &str) -> Result<Drafts, &'static str> {
    let mut drafts = Drafts::new();
    let selected_provider = first_text(parsed, &["model_provider"]);
    let selected_model = first_text(parsed, &["model"]);
    let openai_base = first_text(parsed, &["openai_base_url"]);

    if (selected_provider.is_empty() || selected_provider == "openai") && !openai_base.is_empty() {
        let key = if !openai_auth_key.is_empty() {
            openai_auth_key.to_owned()
        } else {
            usable_secret(parsed.get("openai_api_key"))
        };
        let key = Value::String(key);
        let base = Value::String(openai_base);
        if let Some(index) = drafts.provider(Some(&json!("openai")), Some(&base), true)? {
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
        let source_value = Value::Object(source.clone());
        let raw_name = first_text(&source_value, &["name"]);
        let provider_name = if raw_name.is_empty() {
            label(Some(&Value::String(identifier.clone())), MAX_LABEL_CHARS)
        } else {
            raw_name
        };
        let base = first_text(&source_value, &["base_url", "api_base"]);
        let name_value = Value::String(provider_name);
        let base_value = Value::String(base);
        let Some(index) = drafts.provider(Some(&name_value), Some(&base_value), true)? else {
            continue;
        };
        drafts.add_key_records(index, &source_value)?;
        let identifier_label = label(Some(&Value::String(identifier.clone())), MAX_LABEL_CHARS);
        if !openai_auth_key.is_empty()
            && identifier_label == selected_provider
            && boolean(source.get("requires_openai_auth"), false)
        {
            let key = Value::String(openai_auth_key.to_owned());
            drafts.items[index].add_key(&mut drafts.quota, "default".into(), Some(&key))?;
        }
        let mut models = model_records(source.get("models"));
        if models.is_empty() && !first_text(&source_value, &["model"]).is_empty() {
            models = model_records(source.get("model"));
        }
        if identifier_label == selected_provider && !selected_model.is_empty() {
            models.push(json!({"model":selected_model}));
        }
        let surface = surface_from_values(&[source.get("wire_api"), source.get("provider_type")]);
        for model in models {
            drafts.add_model(index, &model, "", surface, None)?;
        }
    }
    Ok(drafts)
}

fn add_claude_provider(drafts: &mut Drafts, settings: &Value) -> Result<(), &'static str> {
    let env = mapping(settings.get("env"));
    let Some(index) =
        drafts.provider(Some(&json!("claude")), env.get("ANTHROPIC_BASE_URL"), true)?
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
    .filter_map(|name| env.get(*name))
    .find(|value| truthy(value));
    drafts.items[index].add_key(&mut drafts.quota, "default".into(), key)?;
    let models = [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
    ]
    .iter()
    .map(|name| text(env.get(*name)))
    .collect::<Vec<_>>();
    add_unique_models(drafts, index, models, "anthropic")?;
    Ok(())
}

fn codex(home: &Path) -> Result<Value, &'static str> {
    let parsed = parse_codex_config(home)?;
    let auth_key = read_codex_openai_key(home);
    import_codex_data(&parsed, &auth_key)?.result("codex-current")
}

fn claude(home: &Path) -> Result<Value, &'static str> {
    let parsed = parse_claude_settings(home)?;
    let mut drafts = Drafts::new();
    add_claude_provider(&mut drafts, &parsed)?;
    drafts.result("claude-current")
}

pub fn import(app: &str, home: &Path) -> Result<Value, &'static str> {
    match app {
        "codex" => codex(home),
        "claude" => claude(home),
        _ => Err("unsupported current client"),
    }
}

pub fn replace_config(doc: &mut Value, imported: &Value) -> Result<(), &'static str> {
    let imported = imported
        .get("providers")
        .and_then(Value::as_array)
        .ok_or("invalid import")?;
    let mut providers = Map::new();
    let mut models = vec![];
    for provider in imported {
        let name = text(provider.get("name"));
        if name.is_empty() || providers.contains_key(&name) {
            return Err("invalid provider import");
        }
        let keys = provider
            .get("api_keys")
            .and_then(Value::as_array)
            .ok_or("invalid provider keys")?;
        let entries = keys
            .iter()
            .map(|k| json!({"name":k["name"],"value":k["value"]}))
            .collect::<Vec<_>>();
        providers.insert(name.clone(),json!({"enabled":provider["enabled"],"api_base":provider["api_base"],"api_keys":entries}));
        for model in provider
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let key = text(model.get("api_key"));
            if !safe_key(&key) {
                return Err("invalid imported credential");
            }
            let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
            models.push(json!({"model_name":model["model_name"],"litellm_params":{"model":model["litellm_model"],"api_base":provider["api_base"],"api_key":key,"order":1},"model_info":{"id":id,"provider":name,"api_key_name":model["api_key_name"],"upstream_url_surface":model["upstream_url_surface"]}}));
        }
    }
    doc["providers"] = Value::Object(providers);
    doc["model_list"] = models.into();
    let names = doc["model_list"]
        .as_array()
        .ok_or("invalid models")?
        .iter()
        .map(|m| m["model_name"].clone())
        .collect::<Vec<_>>();
    if let Some(groups) = doc
        .pointer_mut("/litellm_settings/public_model_groups")
        .and_then(Value::as_array_mut)
    {
        *groups = names;
    }
    Ok(())
}

fn safe_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && !value.chars().any(char::is_control)
        && !value.starts_with("os.environ/")
        && !value.starts_with("env:")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_current_import_builds_selected_provider_without_leaking_summary() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'corp'\nmodel = 'gpt-6'\n[model_providers.corp]\nname = 'Corp'\nbase_url = 'https://api.example/v1'\napi_key = 'secret-test'\nmodels = ['gpt-6']\n",
        )
        .unwrap();
        let imported = import("codex", dir.path()).unwrap();
        let provider = &imported["providers"][0];
        assert_eq!(provider["name"], "Corp");
        assert_eq!(provider["models"].as_array().unwrap().len(), 2);
        assert_eq!(provider["models"][0]["litellm_model"], "openai/gpt-6");
        assert_eq!(
            provider["models"][0]["upstream_url_surface"],
            "openai/responses"
        );
        assert_eq!(
            imported["summary"],
            json!({"providers":1,"models":2,"skipped":0})
        );
        assert!(!imported["summary"].to_string().contains("secret-test"));
    }

    #[test]
    fn codex_current_infers_openai_chat_surface_for_non_native_model() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'openai'\nmodel = 'current-model'\nopenai_base_url = 'https://proxy.example.test/v1/'\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-codex-import"}"#,
        )
        .unwrap();
        let imported = import("codex", dir.path()).unwrap();
        let provider = &imported["providers"][0];
        assert_eq!(provider["name"], "openai");
        assert_eq!(provider["api_base"], "https://proxy.example.test/v1");
        assert_eq!(provider["api_key"], "sk-codex-import");
        assert_eq!(
            provider["models"][0]["litellm_model"],
            "openai/current-model"
        );
        assert_eq!(provider["models"][0]["upstream_url_surface"], "openai/chat");
        assert_eq!(imported["summary"]["skipped"], 0);
    }

    #[test]
    fn codex_current_custom_chat_provider_keeps_surface_separate_from_model_prefix() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'corp'\nmodel = 'chat-model'\n[model_providers.corp]\nname = 'Corp'\nbase_url = 'https://api.example/v1'\nwire_api = 'chat'\napi_key = 'secret-test'\nmodels = ['chat-model']\n",
        )
        .unwrap();
        let imported = import("codex", dir.path()).unwrap();
        let models = imported["providers"][0]["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        for model in models {
            assert_eq!(model["litellm_model"], "openai/chat-model");
            assert_eq!(model["upstream_url_surface"], "openai/chat");
        }
    }

    #[test]
    fn codex_current_counts_unusable_providers_as_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'none'\n[model_providers.bad]\nname = 'Bad'\nbase_url = 'not-a-url'\napi_key = 'secret-bad'\n[model_providers.nokey]\nname = 'No Key'\nbase_url = 'https://nokey.example/v1'\nenv_key = 'DO_NOT_RESOLVE'\n[model_providers.ok]\nname = 'Ok'\nbase_url = 'https://ok.example/v1'\napi_key = 'secret-ok'\nmodels = ['gpt-6']\n",
        )
        .unwrap();
        let imported = import("codex", dir.path()).unwrap();
        assert_eq!(imported["providers"].as_array().unwrap().len(), 1);
        assert_eq!(
            imported["summary"],
            json!({"providers":1,"models":1,"skipped":2})
        );
    }

    #[test]
    fn codex_current_without_importable_provider_succeeds_with_skip_count() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'custom'\nmodel = 'custom-model'\n[model_providers.custom]\nbase_url = 'https://custom.example.test/v1'\nenv_key = 'UNSAFE_EXTERNAL_IMPORT_TOKEN'\n",
        )
        .unwrap();
        let imported = import("codex", dir.path()).unwrap();
        assert_eq!(imported["providers"], json!([]));
        assert_eq!(
            imported["summary"],
            json!({"providers":0,"models":0,"skipped":1})
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_current_ignores_symlinked_auth_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("auth-target.json");
        fs::write(&target, r#"{"OPENAI_API_KEY":"sk-codex-import"}"#).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("auth.json")).unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'openai'\nmodel = 'current-model'\nopenai_base_url = 'https://proxy.example.test/v1'\n",
        )
        .unwrap();
        let imported = import("codex", dir.path()).unwrap();
        assert_eq!(imported["providers"], json!([]));
        assert_eq!(
            imported["summary"],
            json!({"providers":0,"models":0,"skipped":1})
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_current_rejects_symlinked_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.toml");
        fs::write(
            &target,
            "model_provider = 'openai'\nopenai_base_url = 'https://proxy.example.test/v1'\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("config.toml")).unwrap();
        let error = import("codex", dir.path()).unwrap_err();
        assert!(error.contains("symbolic link"), "{error}");
    }

    #[test]
    fn codex_current_maps_auth_to_selected_custom_provider_only_when_required() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'required'
model = 'required-model'
[model_providers.required]
base_url = 'https://required.example.test/v1'
wire_api = 'responses'
requires_openai_auth = true
[model_providers.unselected]
base_url = 'https://unselected.example.test/v1'
wire_api = 'responses'
requires_openai_auth = false
models = ['unselected-model']
",
        )
        .unwrap();
        fs::write(
            dir.path().join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-selected-auth"}"#,
        )
        .unwrap();
        let imported = import("codex", dir.path()).unwrap();
        assert_eq!(imported["summary"]["providers"], 1);
        assert_eq!(imported["providers"][0]["name"], "required");
        assert_eq!(imported["providers"][0]["api_key"], "sk-selected-auth");
    }

    #[test]
    fn claude_current_import_builds_anthropic_provider() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.example/v1","ANTHROPIC_AUTH_TOKEN":"secret-test","ANTHROPIC_MODEL":"claude-opus"}}"#,
        )
        .unwrap();
        let imported = import("claude", dir.path()).unwrap();
        assert_eq!(
            imported["providers"][0]["models"][0]["upstream_url_surface"],
            "anthropic"
        );
        assert_eq!(
            imported["providers"][0]["models"][0]["litellm_model"],
            "anthropic/claude-opus"
        );
    }

    #[test]
    fn claude_current_keeps_provider_when_no_models_are_configured() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.example/v1/","ANTHROPIC_AUTH_TOKEN":"secret-test"}}"#,
        )
        .unwrap();
        let imported = import("claude", dir.path()).unwrap();
        let provider = &imported["providers"][0];
        assert_eq!(provider["name"], "claude");
        assert_eq!(provider["api_base"], "https://api.example/v1");
        assert_eq!(provider["models"], json!([]));
        assert_eq!(
            imported["summary"],
            json!({"providers":1,"models":0,"skipped":0})
        );
    }

    #[test]
    fn claude_current_without_importable_provider_succeeds_with_skip_count() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.json"), r#"{"env":{}}"#).unwrap();
        let imported = import("claude", dir.path()).unwrap();
        assert_eq!(imported["providers"], json!([]));
        assert_eq!(
            imported["summary"],
            json!({"providers":0,"models":0,"skipped":1})
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_current_follows_a_symlinked_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings-target.json");
        fs::write(
            &target,
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.example/v1","ANTHROPIC_AUTH_TOKEN":"secret-test","ANTHROPIC_MODEL":"claude-opus"}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("settings.json")).unwrap();
        let imported = import("claude", dir.path()).unwrap();
        assert_eq!(imported["summary"]["providers"], 1);
        assert_eq!(
            imported["providers"][0]["models"][0]["model_name"],
            "claude-opus"
        );
    }
}
