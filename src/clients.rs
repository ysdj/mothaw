use crate::{
    App,
    activity::files,
    config::{local_api_key, save, token},
    core::Failure,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
mod antigravity;
mod support;
const BAD: Failure = ("invalid_editor", "Unknown client document");
const CONFLICT: Failure = (
    "revision_conflict",
    "The client file changed; reload before applying",
);
const INVALID: Failure = ("invalid_config", "Invalid client document");
const IO: Failure = (
    "persistence_error",
    "Unable to read or write the client file",
);
const DIRECT_ACTION_INVALID: Failure = ("invalid_action", "Invalid direct API settings");
const DIRECT_AUTH_INVALID: Failure = ("invalid_action", "Invalid API authentication method");
const DIRECT_KEY_INVALID: Failure = ("invalid_secret", "Enter the direct API key again");
const DIRECT_STATE_WRITE_FAILURE: Failure = (
    "domain_error",
    "The direct API connection could not be saved",
);
const CODEX_LOCAL_PROVIDER_ID: &str = "custom";
const CODEX_DIRECT_PROVIDER_ID: &str = "young-router-direct";
const LOCAL_KEY_UNAVAILABLE: Failure = (
    "domain_error",
    "The local proxy's master key could not be read from its config; the client was not switched to it.",
);
const DOMAINS: [&str; 4] = ["codex", "claude", "antigravity", "clients"];
const CLAUDE_PLUGIN_OWNED_FIELDS: [&str; 4] = [
    "modelPicker",
    "modelSettings",
    "enabledPlugins",
    "extraKnownMarketplaces",
];
const CODEX_SUPPORTED_FEATURE_KEYS: [&str; 29] = [
    "fast_mode",
    "goals",
    "apps",
    "plugins",
    "plugin_sharing",
    "hooks",
    "collab",
    "collaboration_modes",
    "computer_use",
    "browser_use",
    "in_app_browser",
    "image_generation",
    "multi_agent",
    "multi_agent_mode",
    "connectors",
    "memories",
    "request_permissions",
    "web_search",
    "network_proxy",
    "prevent_idle_sleep",
    "remote_models",
    "remote_plugin",
    "code_mode",
    "js_repl",
    "experimental_use_unified_exec_tool",
    "shell_snapshot",
    "shell_tool",
    "skill_mcp_dependency_install",
    "personality",
];
const CODEX_CORE_SCALAR_KEYS: &[&str] = &[
    "model",
    "model_catalog_json",
    "review_model",
    "model_provider",
    "openai_base_url",
    "cli_auth_credentials_store",
    "forced_login_method",
    "profile",
    "model_reasoning_effort",
    "plan_mode_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
    "service_tier",
    "personality",
    "oss_provider",
    "web_search",
    "model_context_window",
    "model_auto_compact_token_limit",
    "model_auto_compact_token_limit_scope",
    "tool_output_token_limit",
    "file_opener",
    "include_apps_instructions",
    "include_collaboration_mode_instructions",
    "include_environment_context",
    "include_permissions_instructions",
];

fn local_claude_endpoint(configured: &str, endpoint: &str) -> bool {
    if configured.trim().is_empty() || endpoint.trim().is_empty() {
        return false;
    }
    // Match model-list-plugin's endpoint_root: either spelling may carry the
    // /v1 suffix or a trailing slash for the same gateway.
    let root = |value: &str| {
        let mut root = value.trim().trim_end_matches('/').to_ascii_lowercase();
        if root.ends_with("/v1") {
            root.truncate(root.len() - 3);
        }
        root.trim_end_matches('/').to_owned()
    };
    root(configured) == root(endpoint)
}

fn claude_messages_base(value: &str) -> String {
    support::anthropic_base_url(value)
}

fn read_claude_connection(path: &Path) -> Option<Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
}

fn store_claude_connection(path: &Path, value: &Value) -> Result<(), Failure> {
    let body = serde_json::to_string_pretty(value).map_err(|_| IO)? + "\n";
    save(path, &body).map_err(|_| IO)
}

fn codex_direct_text(value: Option<&Value>, limit: usize) -> Option<String> {
    let value = value?.as_str()?.trim();
    (!value.is_empty() && value.chars().count() <= limit && !value.contains(['\0', '\n', '\r']))
        .then(|| value.to_owned())
}

fn normalise_codex_direct_connection(value: &Value) -> Option<Value> {
    let value = value.as_object()?;
    let provider = codex_direct_text(value.get("provider"), 4096);
    let optional = matches!(provider.as_deref(), Some("openai" | "official"));
    let base_url = support::direct_api_url(
        value
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        optional,
    )
    .ok()?;
    let mut result = serde_json::Map::new();
    result.insert("base_url".into(), base_url.into());
    if let Some(provider) = provider {
        result.insert("provider".into(), provider.into());
    }
    for field in [
        "model",
        "model_catalog_url",
        "auth_mode",
        "env_key",
        "env_model",
        "web_search",
    ] {
        if let Some(text) = codex_direct_text(value.get(field), 4096) {
            result.insert(field.into(), text.into());
        }
    }
    if let Some(key) = value.get("api_key").and_then(Value::as_str)
        && !key.is_empty()
        && key.chars().count() <= 16384
        && !key.contains(['\0', '\n', '\r'])
    {
        result.insert("api_key".into(), key.into());
    }
    if let Some(supports) = value
        .get("supports_standalone_web_search")
        .and_then(Value::as_bool)
    {
        result.insert("supports_standalone_web_search".into(), supports.into());
    }
    Some(Value::Object(result))
}

fn codex_route_state_path(app: &App) -> PathBuf {
    crate::runtime_paths::install_root(&app.file).join("client-routes.json")
}

fn read_codex_route_state(app: &App) -> serde_json::Map<String, Value> {
    fs::read_to_string(codex_route_state_path(app))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn read_codex_direct_connection(app: &App) -> Option<Value> {
    read_codex_route_state(app)
        .get("codex")
        .and_then(Value::as_object)
        .and_then(|entry| entry.get("direct_connection"))
        .and_then(normalise_codex_direct_connection)
}

fn store_codex_direct_connection(app: &App, connection: Option<&Value>) -> Result<(), Failure> {
    let mut state = read_codex_route_state(app);
    let mut entry = state
        .get("codex")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(connection) = connection.and_then(normalise_codex_direct_connection) {
        entry.insert("direct_connection".into(), connection);
    } else {
        entry.remove("direct_connection");
    }
    if entry.is_empty() {
        state.remove("codex");
    } else {
        state.insert("codex".into(), Value::Object(entry));
    }
    let body = serde_json::to_string_pretty(&Value::Object(state))
        .map_err(|_| DIRECT_STATE_WRITE_FAILURE)?
        + "\n";
    save(&codex_route_state_path(app), &body).map_err(|_| DIRECT_STATE_WRITE_FAILURE)
}

fn claude_code_remembered(settings: &Value) -> Value {
    let env = settings.get("env").and_then(Value::as_object);
    let raw_url = env
        .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let base_url = if raw_url.is_empty() {
        String::new()
    } else {
        claude_messages_base(raw_url)
    };
    let bearer = env
        .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let api_key = env
        .and_then(|env| env.get("ANTHROPIC_API_KEY"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let auth_mode = if !api_key.is_empty() && bearer.is_empty() {
        "x-api-key"
    } else {
        "bearer"
    };
    let key = if auth_mode == "x-api-key" {
        api_key
    } else {
        bearer
    };
    let mut remembered = json!({
        "provider":if base_url.is_empty() { "official" } else { "gateway" },
        "base_url":base_url,
        "auth_mode":auth_mode
    });
    if let Some(model) = settings.get("model").and_then(Value::as_str).map(str::trim)
        && !model.is_empty()
    {
        remembered["model"] = model.into();
    }
    if let Some(model) = env
        .and_then(|env| env.get("ANTHROPIC_MODEL"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        remembered["env_model"] = model.into();
    }
    if !key.is_empty() {
        remembered["api_key"] = key.into();
    }
    remembered
}

fn claude_desktop_remembered(config: &Value) -> Value {
    let url = config
        .get("inferenceGatewayBaseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if url.is_empty() {
        return json!({"provider":"official","base_url":"","auth_mode":"bearer"});
    }
    let provider = config
        .get("inferenceProvider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .unwrap_or("gateway");
    let auth_mode = config
        .get("inferenceGatewayAuthScheme")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .unwrap_or("bearer");
    let mut remembered = json!({
        "provider":provider,
        "base_url":url,
        "auth_mode":auth_mode
    });
    if let Some(key) = config
        .get("inferenceGatewayApiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        remembered["api_key"] = key.into();
    }
    remembered
}

fn leave_claude_code(current: &Value, remembered: &Value) -> Result<Value, ()> {
    let mut root = current.as_object().cloned().ok_or(())?;
    let mut env = root
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_MODEL",
    ] {
        env.remove(key);
    }
    let base_url = remembered
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let provider = remembered
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("gateway");
    if !base_url.is_empty() && provider != "official" {
        env.insert(
            "ANTHROPIC_BASE_URL".into(),
            claude_messages_base(base_url).into(),
        );
    }
    if let Some(key) = remembered
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        env.insert(
            if remembered.get("auth_mode").and_then(Value::as_str) == Some("x-api-key") {
                "ANTHROPIC_API_KEY"
            } else {
                "ANTHROPIC_AUTH_TOKEN"
            }
            .into(),
            key.into(),
        );
    }
    if let Some(model) = remembered
        .get("env_model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
    {
        env.insert("ANTHROPIC_MODEL".into(), model.into());
    }
    if let Some(model) = remembered
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
    {
        root.insert("model".into(), model.into());
    } else {
        root.remove("model");
    }
    root.insert("env".into(), Value::Object(env));
    let candidate = Value::Object(root);
    support::claude_settings_valid(&candidate)
        .then_some(candidate)
        .ok_or(())
}

fn leave_claude_desktop(current: &Value, remembered: &Value) -> Result<Value, ()> {
    let mut root = current.as_object().cloned().ok_or(())?;
    let base_url = remembered
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let provider = remembered
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("gateway");
    if provider == "official" || base_url.is_empty() {
        for key in [
            "inferenceProvider",
            "inferenceGatewayBaseUrl",
            "inferenceGatewayAuthScheme",
            "inferenceGatewayApiKey",
        ] {
            root.remove(key);
        }
    } else {
        root.insert("inferenceProvider".into(), provider.into());
        root.insert("inferenceGatewayBaseUrl".into(), base_url.into());
        root.insert(
            "inferenceGatewayAuthScheme".into(),
            remembered
                .get("auth_mode")
                .and_then(Value::as_str)
                .unwrap_or("bearer")
                .into(),
        );
        if let Some(key) = remembered
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            root.insert("inferenceGatewayApiKey".into(), key.into());
        } else {
            root.remove("inferenceGatewayApiKey");
        }
    }
    let candidate = Value::Object(root);
    support::claude_desktop_valid(&candidate)
        .then_some(candidate)
        .ok_or(())
}

fn generated_claude_models_path(app: &App) -> PathBuf {
    app.runtime
        .join("client-state/claude-generated-models.json")
}

fn read_generated_claude_models(app: &App, client: &str) -> Vec<String> {
    fs::read_to_string(generated_claude_models_path(app))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.get(client).and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn write_generated_claude_models(app: &App, client: &str, names: &[String]) -> Result<(), Failure> {
    let path = generated_claude_models_path(app);
    let mut root = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if names.is_empty() {
        root.remove(client);
    } else {
        root.insert(client.into(), json!(names));
    }
    if root.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(IO),
        }
    } else {
        let body = serde_json::to_string_pretty(&Value::Object(root)).map_err(|_| INVALID)? + "\n";
        save(&path, &body).map_err(|_| IO)
    }
}

fn desktop_model_list_enabled(app: &App, config: &Value) -> bool {
    let generated = read_generated_claude_models(app, "claudeDesktop");
    if generated.is_empty() {
        return false;
    }
    let current = config
        .get("inferenceModels")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    row.as_str()
                        .or_else(|| row.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();
    let recorded = generated
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    !current.is_empty() && (current.is_subset(&recorded) || recorded.is_subset(&current))
}

fn derived_desktop_alias(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("claude-mythos-") else {
        return false;
    };
    rest.len() == 6 && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The model IDs a managed Codex catalog already names, or None when the file
/// is missing or unreadable. An empty list is a real (unusable) catalog, not a
/// missing one; the caller distinguishes the two when protecting live views.
fn catalog_model_slugs(path: &Path) -> Option<Vec<String>> {
    let raw = fs::read_to_string(path).ok()?;
    let payload: Value = serde_json::from_str(&raw).ok()?;
    let object = payload.as_object()?;
    let Some(models) = object.get("models") else {
        return Some(Vec::new());
    };
    let rows = models.as_array()?;
    let mut names = Vec::with_capacity(rows.len());
    for row in rows {
        let slug = row.get("slug")?.as_str()?.trim();
        if slug.is_empty() {
            return None;
        }
        names.push(slug.to_owned());
    }
    Some(names)
}

/// Which document carries the credential the active Codex provider sends.
/// The carrier is part of the Edit API fingerprint: a key in ``auth.json`` and
/// the same key in the provider's bearer field are different connections.
fn codex_provider_auth_mode(active: &str, provider: Option<&toml::Table>) -> &'static str {
    if active == "openai" {
        return "openai_auth";
    }
    let Some(provider) = provider else {
        return "none";
    };
    if provider.contains_key("auth") {
        return "command";
    }
    if provider
        .get("requires_openai_auth")
        .and_then(toml::Value::as_bool)
        == Some(true)
    {
        return "openai_auth";
    }
    if provider
        .get("experimental_bearer_token")
        .is_some_and(support::python_truthy_toml)
    {
        return "bearer";
    }
    if provider
        .get("env_key")
        .is_some_and(support::python_truthy_toml)
    {
        return "env_key";
    }
    "none"
}

fn codex_effective_key(config: &toml::Table, auth: &Value) -> (String, &'static str) {
    let active = config
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("openai");
    let provider = config
        .get("model_providers")
        .and_then(toml::Value::as_table)
        .and_then(|providers| providers.get(active))
        .and_then(toml::Value::as_table);
    let auth_key = auth["OPENAI_API_KEY"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_owned();
    let mode = codex_provider_auth_mode(active, provider);
    let key = match mode {
        "openai_auth" => auth_key,
        "bearer" => provider
            .and_then(|row| row.get("experimental_bearer_token"))
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        "env_key" => provider
            .and_then(|row| row.get("env_key"))
            .and_then(toml::Value::as_str)
            .map(|variable| {
                std::env::var(variable)
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default(),
        "command" => String::new(),
        _ => String::new(),
    };
    (key, mode)
}

type ClaudePickerModel = (String, String, Option<u64>, Option<String>);

fn claude_code_listing_models(app: &App) -> Option<Vec<ClaudePickerModel>> {
    let config = app.current();
    let listing = config.listing_base("/models", true);
    let rows = listing["data"].as_array()?;
    Some(
        rows.iter()
            .filter(|model| model["type"] == "model")
            .filter_map(|model| {
                let public = model["id"].as_str()?.to_owned();
                let window = model["max_input_tokens"].as_u64();
                let (computed, _) = crate::catalog::claude_picker(&public, window);
                let id = model["claude_alias"]
                    .as_str()
                    .unwrap_or(&computed)
                    .to_owned();
                Some((
                    public,
                    id,
                    window,
                    model["behaves_as"].as_str().map(str::to_owned),
                ))
            })
            .collect(),
    )
}

fn claude_code_picker_with_models(
    app: &App,
    current: &Value,
    models: &[ClaudePickerModel],
) -> Value {
    let previous = current["modelPicker"]["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let model = row["model"].as_str()?.trim();
            (!model.is_empty()).then(|| (model.to_owned(), row.clone()))
        })
        .collect::<HashMap<_, _>>();
    let mut options = Vec::with_capacity(models.len());
    let mut context = current["modelSettings"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (public, model_id, window, behaves_as) in models {
        let base_id = model_id.strip_suffix("[1m]").unwrap_or(model_id);
        let mut option = previous
            .get(model_id)
            .or_else(|| previous.get(base_id))
            .or_else(|| previous.get(public))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        option.insert("model".into(), model_id.clone().into());
        option
            .entry("description")
            .or_insert_with(|| "\u{200b}".into());
        if model_id != public
            && option
                .get("label")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            option.insert("label".into(), public.clone().into());
        }
        if let Some(behaves_as) = behaves_as {
            let next_window = match behaves_as.as_str() {
                "claude-opus-5-5" | "claude-opus-4-8" => 1_000_000,
                _ => 200_000,
            };
            let existing = option.get("behavesAs").and_then(Value::as_str);
            let previous_window = match existing {
                Some("claude-opus-5-5" | "claude-opus-4-8") => Some(1_000_000),
                Some("claude-sonnet-4-6") => Some(200_000),
                _ => None,
            };
            if existing.is_none() || previous_window.is_some_and(|window| window < next_window) {
                option.insert("behavesAs".into(), behaves_as.clone().into());
            }
        }
        options.push(Value::Object(option));

        let desired = window
            .map(|value| Value::from(value.clamp(100_000, 1_000_000)))
            .unwrap_or_else(|| Value::String("auto".into()));
        let base_id = model_id.strip_suffix("[1m]").unwrap_or(model_id);
        let seed = context
            .get(model_id)
            .or_else(|| context.get(base_id))
            .or_else(|| context.get(public))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for launch_id in [model_id.as_str(), base_id] {
            let entry = context
                .entry(launch_id.to_owned())
                .or_insert_with(|| Value::Object(seed.clone()));
            if let Some(entry) = entry.as_object_mut() {
                match entry.get("autoCompactWindow") {
                    None => {
                        entry.insert("autoCompactWindow".into(), desired.clone());
                    }
                    Some(stored) if stored == &desired || stored == "auto" => {
                        entry.insert("autoCompactWindow".into(), desired.clone());
                    }
                    Some(_) if launch_id == base_id && base_id != model_id => {
                        entry.insert("autoCompactWindow".into(), desired.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    let mut next = current.clone();
    // Keep a local Claude Code session on an id actually named by the
    // generated picker. Public ids remain untouched for users pointed at
    // another API. A route that moves to 1M is launched through the suffixed
    // row so the client reads the correct window and effort tier.
    if current
        .pointer("/env/ANTHROPIC_BASE_URL")
        .and_then(Value::as_str)
        .is_some_and(|url| {
            let endpoint = app.proxy_endpoint.lock().unwrap().clone();
            local_claude_endpoint(url, &endpoint)
        })
    {
        let chosen = current
            .pointer("/env/ANTHROPIC_MODEL")
            .and_then(Value::as_str)
            .or_else(|| current["model"].as_str())
            .unwrap_or_default()
            .trim();
        let chosen_base = chosen.strip_suffix("[1m]").unwrap_or(chosen);
        if let Some((_, model_id, _, _)) = models.iter().find(|(public, model_id, _, _)| {
            public == chosen
                || public == chosen_base
                || model_id == chosen
                || model_id.strip_suffix("[1m]").unwrap_or(model_id) == chosen_base
        }) {
            if next
                .pointer("/env/ANTHROPIC_MODEL")
                .and_then(Value::as_str)
                .is_some()
            {
                next["env"]["ANTHROPIC_MODEL"] = model_id.clone().into();
            }
            if next["model"].as_str().is_some() {
                next["model"] = model_id.clone().into();
            }
        }
    }
    let live_ids = models
        .iter()
        .flat_map(|(_, model_id, _, _)| {
            [
                model_id.as_str(),
                model_id.strip_suffix("[1m]").unwrap_or(model_id),
            ]
        })
        .collect::<std::collections::HashSet<_>>();
    for (public, model_id, _, _) in models {
        let base_id = model_id.strip_suffix("[1m]").unwrap_or(model_id);
        if model_id == public || public == base_id || live_ids.contains(public.as_str()) {
            continue;
        }
        let Some(current_window) = context
            .get(model_id)
            .and_then(|entry| entry.get("autoCompactWindow"))
            .cloned()
        else {
            continue;
        };
        let Some(stale) = context.get(public).and_then(Value::as_object) else {
            continue;
        };
        if stale.keys().all(|field| field == "autoCompactWindow")
            && (stale.get("autoCompactWindow") == Some(&current_window)
                || stale.get("autoCompactWindow") == Some(&Value::String("auto".into())))
        {
            context.remove(public);
        }
    }
    let live_legacy_aliases = models
        .iter()
        .filter_map(|(_, model_id, _, _)| {
            model_id
                .strip_suffix("[1m]")
                .unwrap_or(model_id)
                .strip_prefix("claude-mythos-")
                .map(|digest| format!("claude-fable-{digest}"))
        })
        .collect::<std::collections::HashSet<_>>();
    let protected = [
        current["model"].as_str().unwrap_or_default(),
        current
            .pointer("/env/ANTHROPIC_MODEL")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    ];
    context.retain(|key, entry| {
        if live_ids.contains(key.as_str()) || protected.contains(&key.as_str()) {
            return true;
        }
        let lower = key.to_ascii_lowercase();
        let lower = lower.strip_suffix("[1m]").unwrap_or(&lower);
        let derived = ["claude-mythos-", "claude-fable-"].iter().any(|family| {
            lower.strip_prefix(family).is_some_and(|digest| {
                digest.len() == 6 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        });
        !derived
            || live_legacy_aliases.contains(key)
            || entry
                .as_object()
                .is_none_or(|fields| fields.keys().any(|field| field != "autoCompactWindow"))
    });
    if !next["modelPicker"].is_object() {
        next["modelPicker"] = json!({"replaceBuiltInOptions": true});
    } else {
        next["modelPicker"]["replaceBuiltInOptions"] = Value::Bool(true);
    }
    next["modelPicker"]["options"] = options.into();
    if !context.is_empty() {
        next["modelSettings"] = Value::Object(context);
    }
    next
}

fn desktop_entry_names(config: &Value) -> Vec<String> {
    config
        .get("inferenceModels")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    row.as_str()
                        .or_else(|| row.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn codex_snapshot_features(config: &toml::Table) -> Value {
    let configured = config.get("features").and_then(toml::Value::as_table);
    let mut features = serde_json::Map::new();
    for key in CODEX_SUPPORTED_FEATURE_KEYS {
        features.insert(
            key.to_owned(),
            configured
                .and_then(|features| features.get(key))
                .and_then(toml::Value::as_bool)
                .map(Value::Bool)
                .unwrap_or(Value::Null),
        );
    }
    for (key, value) in configured.into_iter().flatten() {
        if key.ends_with("_use") {
            features.insert(
                key.clone(),
                value.as_bool().map(Value::Bool).unwrap_or(Value::Null),
            );
        }
    }
    Value::Object(features)
}

fn surface_feature_keys_from_mcp(payload: &Value) -> Option<Vec<String>> {
    let surfaces = payload
        .pointer("/mcpServers/cua_repl/env/CUA_REPL_ENABLED_SURFACES")?
        .as_str()?;
    let mut keys: Vec<_> = surfaces
        .split(',')
        .map(str::trim)
        .filter(|surface| !surface.is_empty())
        .map(|surface| format!("{surface}_use"))
        .collect();
    keys.sort();
    Some(keys)
}

fn mcp_surface_names(payload: &Value) -> Option<Vec<String>> {
    let surfaces = payload
        .pointer("/mcpServers/cua_repl/env/CUA_REPL_ENABLED_SURFACES")?
        .as_str()?;
    Some(
        surfaces
            .split(',')
            .map(str::trim)
            .filter(|surface| !surface.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn bundled_plugin_id(name: &str) -> String {
    if name.contains('@') {
        name.to_owned()
    } else {
        format!("{name}@openai-bundled")
    }
}

fn plugin_serves_surface(root: &Path, surface: &str) -> bool {
    let Ok(skills) = fs::read_dir(root.join("skills")) else {
        return false;
    };
    skills.flatten().any(|entry| {
        let path = entry.path();
        path.is_dir()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == surface || name.contains(surface))
    })
}

fn codex_app_resource_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        PathBuf::from("/Applications/ChatGPT.app/Contents/Resources"),
        PathBuf::from("/Applications/Codex.app/Contents/Resources"),
    ];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        roots.push(home.join("Applications/ChatGPT.app/Contents/Resources"));
        roots.push(home.join("Applications/Codex.app/Contents/Resources"));
    }
    roots
}

/// Discover the bundled desktop surface plugins reported by the installed
/// Codex resources, falling back to the plugin cache used by both the app and
/// its CLI. The result maps each `<surface>_use` feature to the plugin id that
/// serves it, plus the shared CUA runtime plugin id.
fn installed_surface_plugins(
    home: &Path,
) -> Result<(HashMap<String, String>, Option<String>), Failure> {
    let codex_home = crate::activity::codex_home(home);
    let mut plugins: Vec<(String, PathBuf)> = Vec::new();
    let mut runtime: Option<(String, Vec<String>)> = None;

    if let Some(resources) = codex_app_resource_roots().into_iter().find(|resources| {
        resources
            .join("plugins/openai-bundled/.agents/plugins/marketplace.json")
            .is_file()
    }) {
        let marketplace_path =
            resources.join("plugins/openai-bundled/.agents/plugins/marketplace.json");
        let payload = fs::read_to_string(&marketplace_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .filter(Value::is_object)
            .ok_or((
                "invalid_action",
                "Codex bundled plugin marketplace is malformed",
            ))?;
        let entries = payload.get("plugins").and_then(Value::as_array).ok_or((
            "invalid_action",
            "Codex bundled plugin marketplace is malformed",
        ))?;
        for entry in entries {
            let (Some(name), Some(relative)) = (
                entry.get("name").and_then(Value::as_str),
                entry.pointer("/source/path").and_then(Value::as_str),
            ) else {
                continue;
            };
            let root = resources.join("plugins/openai-bundled").join(relative);
            if !root.is_dir() {
                continue;
            }
            if runtime.is_none()
                && let Some(surfaces) = fs::read_to_string(root.join(".mcp.json"))
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .as_ref()
                    .and_then(mcp_surface_names)
            {
                runtime = Some((name.to_owned(), surfaces));
            }
            plugins.push((name.to_owned(), root));
        }
    }

    let mut cache_plugins = Vec::new();
    let mut cache_runtime: Option<(String, Vec<String>)> = None;
    if let Ok(groups) = fs::read_dir(codex_home.join("plugins/cache/openai-bundled")) {
        for group in groups.flatten() {
            let Some(plugin_name) = group.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(versions) = fs::read_dir(group.path()) else {
                continue;
            };
            for version in versions.flatten() {
                let root = version.path();
                if !root.is_dir() {
                    continue;
                }
                if cache_runtime.is_none()
                    && let Some(surfaces) = fs::read_to_string(root.join(".mcp.json"))
                        .ok()
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                        .as_ref()
                        .and_then(mcp_surface_names)
                {
                    cache_runtime = Some((plugin_name.clone(), surfaces));
                }
                cache_plugins.push((plugin_name.clone(), root));
            }
        }
    }
    cache_plugins.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    plugins.extend(cache_plugins);
    if cache_runtime.is_some() {
        runtime = cache_runtime;
    }

    let Some((runtime_name, surfaces)) = runtime else {
        return Ok((HashMap::new(), None));
    };
    let mut features = HashMap::new();
    for surface in surfaces {
        if let Some((plugin_name, _)) = plugins
            .iter()
            .find(|(_, root)| plugin_serves_surface(root, &surface))
        {
            features.insert(format!("{surface}_use"), bundled_plugin_id(plugin_name));
        }
    }
    Ok((features, Some(bundled_plugin_id(&runtime_name))))
}

fn executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        path.metadata()
            .map(|metadata| metadata.mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn installed_codex_cli(home: &Path) -> Option<PathBuf> {
    let codex_home = crate::activity::codex_home(home);
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("YOUNG_ROUTER_CODEX_EXECUTABLE") {
        candidates.push(PathBuf::from(path));
    }
    candidates.push(
        codex_home.join("plugins/cache/openai-bundled/codex-cli/CodexCLI.app/Contents/MacOS/codex"),
    );
    candidates.extend(
        codex_app_resource_roots()
            .into_iter()
            .map(|resources| resources.join("codex-cli/CodexCLI.app/Contents/MacOS/codex")),
    );
    candidates.extend(crate::native_codex_catalog::candidates());
    candidates.into_iter().find(|path| executable_file(path))
}

fn install_codex_plugins(home: &Path, ids: &[String]) -> Result<(), Failure> {
    if ids.is_empty() {
        return Ok(());
    }
    let cli = installed_codex_cli(home).ok_or((
        "invalid_action",
        "Codex is not installed, so its Browser and Computer Use plugins cannot be enabled",
    ))?;
    let codex_home = crate::activity::codex_home(home);
    for plugin_id in ids {
        let output = Command::new(&cli)
            .args(["plugin", "add", plugin_id, "--json"])
            .env("CODEX_HOME", &codex_home)
            .stdin(Stdio::null())
            .output()
            .map_err(|_| ("invalid_action", "Codex plugin could not be installed"))?;
        let installed = serde_json::from_slice::<Value>(&output.stdout).ok();
        if !output.status.success() || !installed.is_some_and(|value| value.is_object()) {
            return Err(("invalid_action", "Codex plugin could not be installed"));
        }
    }
    Ok(())
}

fn codex_plugin_enabled(config: &toml::Table, plugin_id: &str) -> Option<bool> {
    config
        .get("plugins")
        .and_then(toml::Value::as_table)
        .and_then(|plugins| plugins.get(plugin_id))
        .and_then(toml::Value::as_table)
        .and_then(|row| row.get("enabled"))
        .and_then(toml::Value::as_bool)
}

/// Synchronize the installed desktop surface plugins with the explicit Codex
/// feature choices already present in the document.
fn codex_surface_sync_patch(app: &App, config: &toml::Table) -> Result<Option<Value>, Failure> {
    let features = config.get("features").and_then(toml::Value::as_table);
    let (feature_plugins, runtime_id) = installed_surface_plugins(&app.home)?;
    if feature_plugins.is_empty() {
        return Ok(None);
    }
    let selected = feature_plugins
        .iter()
        .filter_map(|(feature, plugin_id)| {
            let enabled = features?.get(feature)?.as_bool()?;
            Some((plugin_id.clone(), enabled))
        })
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Ok(None);
    }

    let mut desired_plugins = BTreeMap::new();
    for (plugin_id, _) in &selected {
        desired_plugins.insert(
            plugin_id.clone(),
            codex_plugin_enabled(config, plugin_id) == Some(true),
        );
    }
    for (plugin_id, enabled) in &selected {
        desired_plugins.insert(plugin_id.clone(), *enabled);
    }
    let desired_runtime = selected.iter().any(|(_, enabled)| *enabled);

    let mut changes = desired_plugins
        .iter()
        .filter(|(plugin_id, desired)| {
            **desired != (codex_plugin_enabled(config, plugin_id) == Some(true))
        })
        .map(|(plugin_id, desired)| (plugin_id.clone(), *desired))
        .collect::<Vec<_>>();
    if let Some(runtime_id) = runtime_id.as_deref()
        && codex_plugin_enabled(config, runtime_id) != Some(desired_runtime)
    {
        changes.push((runtime_id.to_owned(), desired_runtime));
    }

    let mut install = desired_plugins
        .iter()
        .filter(|(plugin_id, desired)| {
            **desired && codex_plugin_enabled(config, plugin_id) != Some(true)
        })
        .map(|(plugin_id, _)| plugin_id.clone())
        .collect::<Vec<_>>();
    if desired_runtime
        && let Some(runtime_id) = runtime_id.as_deref()
        && codex_plugin_enabled(config, runtime_id) != Some(true)
    {
        install.push(runtime_id.to_owned());
    }
    install.sort();
    install.dedup();
    install_codex_plugins(&app.home, &install)?;

    if changes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::Array(
            changes
                .into_iter()
                .map(|(id, enabled)| json!({"id": id, "enabled": enabled}))
                .collect(),
        )))
    }
}

fn codex_text_remove_legacy_computer_mcp(text: &str) -> Result<String, Failure> {
    let mut in_target = false;
    let mut retained = String::new();
    for line in text.split_inclusive('\n') {
        let stripped = line.trim();
        if stripped.starts_with('[') && stripped.ends_with(']') {
            in_target = stripped == "[mcp_servers.computer-use]"
                || stripped.starts_with("[mcp_servers.computer-use.");
        }
        if !in_target {
            retained.push_str(line);
        }
    }
    let parsed = toml::from_str::<toml::Table>(&retained).map_err(|_| INVALID)?;
    if parsed
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .is_some_and(toml::Table::is_empty)
    {
        retained = retained
            .split_inclusive('\n')
            .filter(|line| line.trim() != "[mcp_servers]")
            .collect();
    }
    Ok(retained)
}

fn codex_remove_legacy_forced_token_budget(
    text: &str,
    runtime_config_path: &Path,
    codex_home: &Path,
) -> String {
    let resolved_home = fs::canonicalize(codex_home).unwrap_or_else(|_| codex_home.to_path_buf());
    let digest = format!(
        "{:x}",
        Sha256::digest(resolved_home.to_string_lossy().as_bytes())
    );
    let marker = crate::runtime_paths::runtime_directory(runtime_config_path).join(format!(
        ".codex-legacy-token-budget-migrated-{}",
        &digest[..16]
    ));
    match marker.try_exists() {
        Ok(true) | Err(_) => return text.to_owned(),
        Ok(false) => {}
    }

    let parsed = match toml::from_str::<toml::Table>(text) {
        Ok(parsed) => parsed,
        Err(_) => return text.to_owned(),
    };
    let forced = parsed
        .get("features")
        .and_then(toml::Value::as_table)
        .and_then(|features| features.get("token_budget"))
        .and_then(toml::Value::as_bool)
        == Some(true);
    let updated = if forced {
        crate::codex_toml::remove_table_value(text, &["features"], "token_budget")
    } else {
        text.to_owned()
    };
    if updated == text {
        if forced {
            return updated;
        }
    }
    if let Some(parent) = marker.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(marker, "");
    updated
}

const CODEX_PATCH_INVALID: Failure = ("invalid_action", "The Codex settings patch is invalid");

fn codex_table_mut<'a>(
    root: &'a mut toml::Table,
    key: &str,
) -> Result<&'a mut toml::Table, Failure> {
    if !root.contains_key(key) {
        root.insert(key.to_owned(), toml::Value::Table(toml::Table::new()));
    }
    root.get_mut(key)
        .and_then(toml::Value::as_table_mut)
        .ok_or(CODEX_PATCH_INVALID)
}

fn toml_patch_scalar(value: &Value) -> Result<toml::Value, Failure> {
    match value {
        Value::String(value) if !value.contains(['\n', '\r']) => {
            Ok(toml::Value::String(value.clone()))
        }
        Value::Bool(value) => Ok(toml::Value::Boolean(*value)),
        Value::Number(value) if value.is_i64() => Ok(toml::Value::Integer(
            value.as_i64().ok_or(CODEX_PATCH_INVALID)?,
        )),
        Value::Number(value) if value.is_f64() => Ok(toml::Value::Float(
            value.as_f64().ok_or(CODEX_PATCH_INVALID)?,
        )),
        _ => Err(CODEX_PATCH_INVALID),
    }
}

fn codex_advanced_integer(value: &Value) -> Result<Option<i64>, Failure> {
    match value {
        Value::Null => Ok(None),
        Value::String(value) if value.is_empty() => Ok(None),
        Value::String(value) => {
            let text = value.trim();
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(CODEX_PATCH_INVALID);
            }
            let number = text.parse::<i64>().map_err(|_| CODEX_PATCH_INVALID)?;
            (number > 0)
                .then_some(Some(number))
                .ok_or(CODEX_PATCH_INVALID)
        }
        Value::Number(number) => number
            .as_i64()
            .filter(|number| *number > 0)
            .map(Some)
            .ok_or(CODEX_PATCH_INVALID),
        _ => Err(CODEX_PATCH_INVALID),
    }
}

const CODEX_INLINE_PARENT: Failure = (
    "invalid_action",
    "Cannot edit a table while its parent uses inline TOML; edit the raw TOML instead",
);
const CODEX_INLINE_SANDBOX: Failure = (
    "invalid_action",
    "sandbox_workspace_write uses inline TOML; edit the raw TOML instead",
);
const CODEX_INLINE_FEATURES: Failure = (
    "invalid_action",
    "Cannot edit features while its parent uses inline TOML; edit the raw TOML instead",
);
const CODEX_INLINE_AGENTS: Failure = (
    "invalid_action",
    "Cannot edit agents while its parent uses inline TOML; edit the raw TOML instead",
);
const CODEX_INLINE_HISTORY: Failure = (
    "invalid_action",
    "Cannot edit history while its parent uses inline TOML; edit the raw TOML instead",
);
const CODEX_INLINE_SHELL_POLICY: Failure = (
    "invalid_action",
    "Cannot edit shell_environment_policy while its parent uses inline TOML; edit the raw TOML instead",
);

fn codex_edit_failure(error: crate::codex_toml::EditError) -> Failure {
    match error {
        crate::codex_toml::EditError::InvalidValue => CODEX_PATCH_INVALID,
        crate::codex_toml::EditError::InlineParent(parent)
            if parent == "sandbox_workspace_write" =>
        {
            CODEX_INLINE_SANDBOX
        }
        crate::codex_toml::EditError::InlineParent(parent) if parent == "features" => {
            CODEX_INLINE_FEATURES
        }
        crate::codex_toml::EditError::InlineParent(parent) if parent == "agents" => {
            CODEX_INLINE_AGENTS
        }
        crate::codex_toml::EditError::InlineParent(parent) if parent == "history" => {
            CODEX_INLINE_HISTORY
        }
        crate::codex_toml::EditError::InlineParent(parent)
            if parent == "shell_environment_policy" =>
        {
            CODEX_INLINE_SHELL_POLICY
        }
        crate::codex_toml::EditError::InlineParent(_) => CODEX_INLINE_PARENT,
    }
}

fn codex_text_set_table(
    text: &str,
    path: &[&str],
    key: &str,
    value: &toml::Value,
) -> Result<String, Failure> {
    crate::codex_toml::set_table_value(text, path, key, value).map_err(codex_edit_failure)
}

fn codex_text_patch_optional_string(
    text: &str,
    path: Option<&[&str]>,
    key: &str,
    value: &Value,
) -> Result<String, Failure> {
    match value {
        Value::Null => Ok(match path {
            Some(path) => crate::codex_toml::remove_table_value(text, path, key),
            None => crate::codex_toml::remove_top_level_value(text, key),
        }),
        Value::String(value) if !value.contains(['\n', '\r']) => {
            let value = toml::Value::String(value.clone());
            match path {
                Some(path) => codex_text_set_table(text, path, key, &value),
                None => crate::codex_toml::set_top_level_value(text, key, &value)
                    .map_err(codex_edit_failure),
            }
        }
        _ => Err(CODEX_PATCH_INVALID),
    }
}

fn codex_text_patch_optional_bool(
    text: &str,
    path: Option<&[&str]>,
    key: &str,
    value: &Value,
) -> Result<String, Failure> {
    match value {
        Value::Null => Ok(match path {
            Some(path) => crate::codex_toml::remove_table_value(text, path, key),
            None => crate::codex_toml::remove_top_level_value(text, key),
        }),
        Value::Bool(value) => {
            let value = toml::Value::Boolean(*value);
            match path {
                Some(path) => codex_text_set_table(text, path, key, &value),
                None => crate::codex_toml::set_top_level_value(text, key, &value)
                    .map_err(codex_edit_failure),
            }
        }
        _ => Err(CODEX_PATCH_INVALID),
    }
}

fn codex_text_set_sandbox_value(
    text: &str,
    key: &str,
    value: Option<toml::Value>,
) -> Result<String, Failure> {
    let parsed = toml::from_str::<toml::Table>(text).map_err(|_| CODEX_PATCH_INVALID)?;
    if crate::codex_toml::has_table_section(text, &["sandbox_workspace_write"]) {
        return match value {
            Some(value) => codex_text_set_table(text, &["sandbox_workspace_write"], key, &value),
            None => Ok(crate::codex_toml::remove_table_value(
                text,
                &["sandbox_workspace_write"],
                key,
            )),
        };
    }
    if parsed.contains_key("sandbox_workspace_write") {
        return Err(CODEX_INLINE_SANDBOX);
    }
    let Some(value) = value else {
        return Ok(text.to_owned());
    };
    codex_text_set_table(text, &["sandbox_workspace_write"], key, &value)
}

fn codex_text_remove_sandbox(text: &str) -> String {
    let text = crate::codex_toml::remove_top_level_value(text, "sandbox_workspace_write");
    crate::codex_toml::remove_table(&text, &["sandbox_workspace_write"])
}

fn codex_text_apply_permissions_patch(text: &str, value: &Value) -> Result<String, Failure> {
    let patch = value.as_object().ok_or(CODEX_PATCH_INVALID)?;
    let mode = match patch.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if matches!(value.as_str(), "legacy" | "profile" | "unset") => {
            Some(value.as_str())
        }
        _ => return Err(CODEX_PATCH_INVALID),
    };
    let mut result = text.to_owned();
    match mode {
        Some("profile") => {
            result = crate::codex_toml::remove_top_level_value(&result, "sandbox_mode");
            result = codex_text_remove_sandbox(&result);
            if !patch.contains_key("default_permissions") {
                let parsed =
                    toml::from_str::<toml::Table>(&result).map_err(|_| CODEX_PATCH_INVALID)?;
                let profile = parsed
                    .get("default_permissions")
                    .and_then(toml::Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(":workspace")
                    .to_owned();
                result = crate::codex_toml::set_top_level_value(
                    &result,
                    "default_permissions",
                    &toml::Value::String(profile),
                )
                .map_err(codex_edit_failure)?;
            }
        }
        Some("legacy") => {
            result = crate::codex_toml::remove_top_level_value(&result, "default_permissions");
            if !patch.contains_key("sandbox_mode") {
                let parsed =
                    toml::from_str::<toml::Table>(&result).map_err(|_| CODEX_PATCH_INVALID)?;
                let sandbox_mode = parsed
                    .get("sandbox_mode")
                    .and_then(toml::Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("workspace-write")
                    .to_owned();
                result = crate::codex_toml::set_top_level_value(
                    &result,
                    "sandbox_mode",
                    &toml::Value::String(sandbox_mode),
                )
                .map_err(codex_edit_failure)?;
            }
        }
        Some("unset") => {
            result = crate::codex_toml::remove_top_level_value(&result, "default_permissions");
            result = crate::codex_toml::remove_top_level_value(&result, "sandbox_mode");
            result = codex_text_remove_sandbox(&result);
        }
        _ => {}
    }

    if let Some(policy) = patch.get("approval_policy") {
        result = match policy {
            Value::Null => crate::codex_toml::remove_top_level_value(&result, "approval_policy"),
            Value::String(_) | Value::Object(_) => {
                let value = serde_json::from_value::<toml::Value>(policy.clone())
                    .map_err(|_| CODEX_PATCH_INVALID)?;
                crate::codex_toml::set_top_level_value(&result, "approval_policy", &value)
                    .map_err(codex_edit_failure)?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    if let Some(reviewer) = patch.get("approvals_reviewer") {
        result = codex_text_patch_optional_string(&result, None, "approvals_reviewer", reviewer)?;
    }
    if let Some(default_permissions) = patch.get("default_permissions")
        && !matches!(mode, Some("legacy" | "unset"))
    {
        result = codex_text_patch_optional_string(
            &result,
            None,
            "default_permissions",
            default_permissions,
        )?;
    }
    if let Some(sandbox_mode) = patch.get("sandbox_mode")
        && !matches!(mode, Some("profile" | "unset"))
    {
        result = match sandbox_mode {
            Value::Null => crate::codex_toml::remove_top_level_value(&result, "sandbox_mode"),
            Value::String(value)
                if matches!(
                    value.as_str(),
                    "read-only" | "workspace-write" | "danger-full-access"
                ) =>
            {
                crate::codex_toml::set_top_level_value(
                    &result,
                    "sandbox_mode",
                    &toml::Value::String(value.clone()),
                )
                .map_err(codex_edit_failure)?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    if let Some(network_access) = patch.get("network_access")
        && !matches!(mode, Some("profile" | "unset"))
    {
        let value = match network_access {
            Value::Null => None,
            Value::Bool(value) => Some(toml::Value::Boolean(*value)),
            _ => return Err(CODEX_PATCH_INVALID),
        };
        result = codex_text_set_sandbox_value(&result, "network_access", value)?;
    }
    if let Some(writable_roots) = patch.get("writable_roots")
        && !matches!(mode, Some("profile" | "unset"))
    {
        let value = match writable_roots {
            Value::Null => None,
            Value::Array(roots)
                if roots
                    .iter()
                    .all(|root| root.as_str().is_some_and(|root| !root.is_empty())) =>
            {
                Some(
                    serde_json::from_value::<toml::Value>(writable_roots.clone())
                        .map_err(|_| CODEX_PATCH_INVALID)?,
                )
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
        result = codex_text_set_sandbox_value(&result, "writable_roots", value)?;
    }
    Ok(result)
}

fn codex_text_apply_agents_patch(text: &str, value: &Value) -> Result<String, Failure> {
    let patch = value.as_object().ok_or(CODEX_PATCH_INVALID)?;
    let mut result = text.to_owned();
    for (key, item) in patch {
        if !matches!(
            key.as_str(),
            "max_threads" | "max_depth" | "job_max_runtime_seconds" | "interrupt_message"
        ) {
            return Err(CODEX_PATCH_INVALID);
        }
        result = if item.is_null() {
            crate::codex_toml::remove_table_value(&result, &["agents"], key)
        } else {
            let item = if key == "interrupt_message" {
                match item {
                    Value::Bool(value) => toml::Value::Boolean(*value),
                    _ => return Err(CODEX_PATCH_INVALID),
                }
            } else {
                match item.as_i64() {
                    Some(value) if value > 0 => toml::Value::Integer(value),
                    _ => return Err(CODEX_PATCH_INVALID),
                }
            };
            codex_text_set_table(&result, &["agents"], key, &item)?
        };
    }
    Ok(result)
}

fn codex_text_apply_features_patch(text: &str, value: &Value) -> Result<String, Failure> {
    let patch = value.as_object().ok_or(CODEX_PATCH_INVALID)?;
    let mut result = text.to_owned();
    for (key, flag) in patch {
        if !CODEX_SUPPORTED_FEATURE_KEYS.contains(&key.as_str()) && !key.ends_with("_use") {
            return Err(CODEX_PATCH_INVALID);
        }
        result = match flag {
            Value::Null => crate::codex_toml::remove_table_value(&result, &["features"], key),
            Value::Bool(flag) => {
                codex_text_set_table(&result, &["features"], key, &toml::Value::Boolean(*flag))?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    Ok(result)
}

fn codex_text_apply_advanced_patch(
    text: &str,
    value: &Value,
    ignore_file_opener: bool,
) -> Result<String, Failure> {
    let patch = value.as_object().ok_or(CODEX_PATCH_INVALID)?;
    if patch.keys().any(|key| {
        !matches!(
            key.as_str(),
            "shell_environment_inherit"
                | "history_persistence"
                | "agents_max_threads"
                | "agents_max_depth"
                | "file_opener"
                | "mcp_oauth_credentials_store"
        )
    }) {
        return Err(CODEX_PATCH_INVALID);
    }
    let mut result = text.to_owned();
    if let Some(inherit) = patch.get("shell_environment_inherit") {
        result = match inherit {
            Value::Null => crate::codex_toml::remove_table_value(
                &result,
                &["shell_environment_policy"],
                "inherit",
            ),
            Value::String(value) if matches!(value.as_str(), "all" | "core" | "none") => {
                codex_text_set_table(
                    &result,
                    &["shell_environment_policy"],
                    "inherit",
                    &toml::Value::String(value.clone()),
                )?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    if let Some(persistence) = patch.get("history_persistence") {
        result = match persistence {
            Value::Null => {
                crate::codex_toml::remove_table_value(&result, &["history"], "persistence")
            }
            Value::String(value) if matches!(value.as_str(), "save-all" | "none") => {
                codex_text_set_table(
                    &result,
                    &["history"],
                    "persistence",
                    &toml::Value::String(value.clone()),
                )?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    for (source, target) in [
        ("agents_max_threads", "max_threads"),
        ("agents_max_depth", "max_depth"),
    ] {
        let Some(value) = patch.get(source) else {
            continue;
        };
        result = match codex_advanced_integer(value)? {
            Some(number) => {
                codex_text_set_table(&result, &["agents"], target, &toml::Value::Integer(number))?
            }
            None => crate::codex_toml::remove_table_value(&result, &["agents"], target),
        };
    }
    if !ignore_file_opener && let Some(file_opener) = patch.get("file_opener") {
        result = match file_opener {
            Value::Null => crate::codex_toml::remove_top_level_value(&result, "file_opener"),
            Value::String(value)
                if matches!(
                    value.as_str(),
                    "vscode" | "vscode-insiders" | "windsurf" | "cursor" | "none"
                ) =>
            {
                crate::codex_toml::set_top_level_value(
                    &result,
                    "file_opener",
                    &toml::Value::String(value.clone()),
                )
                .map_err(codex_edit_failure)?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    if let Some(store) = patch.get("mcp_oauth_credentials_store") {
        result = match store {
            Value::Null => {
                crate::codex_toml::remove_top_level_value(&result, "mcp_oauth_credentials_store")
            }
            Value::String(value) if matches!(value.as_str(), "auto" | "file" | "keyring") => {
                crate::codex_toml::set_top_level_value(
                    &result,
                    "mcp_oauth_credentials_store",
                    &toml::Value::String(value.clone()),
                )
                .map_err(codex_edit_failure)?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    Ok(result)
}

fn codex_text_apply_enabled_entries_patch(
    text: &str,
    table: &str,
    value: &Value,
) -> Result<String, Failure> {
    let entries = value.as_array().ok_or(CODEX_PATCH_INVALID)?;
    let mut result = text.to_owned();
    for entry in entries {
        let entry = entry.as_object().ok_or(CODEX_PATCH_INVALID)?;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.contains(['\n', '\r']))
            .ok_or(CODEX_PATCH_INVALID)?;
        if entry.get("delete").and_then(Value::as_bool) == Some(true) {
            result = crate::codex_toml::remove_table(&result, &[table, id]);
            continue;
        }
        if let Some(enabled) = entry.get("enabled") {
            result =
                codex_text_patch_optional_bool(&result, Some(&[table, id]), "enabled", enabled)?;
        }
    }
    Ok(result)
}

fn codex_text_apply_mcp_patch(text: &str, value: &Value) -> Result<String, Failure> {
    let entries = value.as_array().ok_or(CODEX_PATCH_INVALID)?;
    let mut result = text.to_owned();
    for entry in entries {
        let entry = entry.as_object().ok_or(CODEX_PATCH_INVALID)?;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.contains(['\n', '\r']))
            .ok_or(CODEX_PATCH_INVALID)?;
        if entry.get("delete").and_then(Value::as_bool) == Some(true) {
            result = crate::codex_toml::remove_table(&result, &["mcp_servers", id]);
            continue;
        }
        for key in ["enabled", "required"] {
            if let Some(value) = entry.get(key) {
                result = codex_text_patch_optional_bool(
                    &result,
                    Some(&["mcp_servers", id]),
                    key,
                    value,
                )?;
            }
        }
        for key in ["command", "url", "bearer_token_env_var"] {
            if let Some(value) = entry.get(key) {
                result = codex_text_patch_optional_string(
                    &result,
                    Some(&["mcp_servers", id]),
                    key,
                    value,
                )?;
            }
        }
        if let Some(env) = entry.get("env") {
            result = match env {
                Value::Null => {
                    crate::codex_toml::remove_table_value(&result, &["mcp_servers", id], "env")
                }
                Value::Object(env) if env.values().all(Value::is_string) => {
                    let value = serde_json::from_value::<toml::Value>(Value::Object(env.clone()))
                        .map_err(|_| CODEX_PATCH_INVALID)?;
                    codex_text_set_table(&result, &["mcp_servers", id], "env", &value)?
                }
                _ => return Err(CODEX_PATCH_INVALID),
            };
        }
        if let Some(args) = entry.get("args") {
            result = match args {
                Value::Null => {
                    crate::codex_toml::remove_table_value(&result, &["mcp_servers", id], "args")
                }
                Value::Array(args) if args.iter().all(Value::is_string) => {
                    let value = serde_json::from_value::<toml::Value>(Value::Array(args.clone()))
                        .map_err(|_| CODEX_PATCH_INVALID)?;
                    codex_text_set_table(&result, &["mcp_servers", id], "args", &value)?
                }
                _ => return Err(CODEX_PATCH_INVALID),
            };
        }
        let Some(transport) = entry.get("transport") else {
            continue;
        };
        result = match transport.as_str() {
            Some("stdio") => {
                let parsed =
                    toml::from_str::<toml::Table>(&result).map_err(|_| CODEX_PATCH_INVALID)?;
                let command = parsed
                    .get("mcp_servers")
                    .and_then(toml::Value::as_table)
                    .and_then(|servers| servers.get(id))
                    .and_then(toml::Value::as_table)
                    .and_then(|server| server.get("command"))
                    .and_then(toml::Value::as_str);
                if !command.is_some_and(|command| !command.trim().is_empty()) {
                    return Err(CODEX_PATCH_INVALID);
                }
                crate::codex_toml::remove_table_value(&result, &["mcp_servers", id], "url")
            }
            Some("http") => {
                let parsed =
                    toml::from_str::<toml::Table>(&result).map_err(|_| CODEX_PATCH_INVALID)?;
                let url = parsed
                    .get("mcp_servers")
                    .and_then(toml::Value::as_table)
                    .and_then(|servers| servers.get(id))
                    .and_then(toml::Value::as_table)
                    .and_then(|server| server.get("url"))
                    .and_then(toml::Value::as_str);
                if !url.is_some_and(|url| !url.trim().is_empty()) {
                    return Err(CODEX_PATCH_INVALID);
                }
                let result =
                    crate::codex_toml::remove_table_value(&result, &["mcp_servers", id], "command");
                crate::codex_toml::remove_table_value(&result, &["mcp_servers", id], "args")
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    Ok(result)
}

fn codex_text_apply_model_selection(
    app: &App,
    text: &str,
    auth: &mut Value,
    selection: &Value,
) -> Result<(String, bool), Failure> {
    let selection = selection.as_object().ok_or(CODEX_PATCH_INVALID)?;
    let model = selection
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .ok_or(CODEX_PATCH_INVALID)?;
    let provider = selection
        .get("provider")
        .map(|value| value.as_str().ok_or(CODEX_PATCH_INVALID))
        .transpose()?
        .unwrap_or_default()
        .trim();
    let deployment = selection
        .get("deployment_id")
        .map(|value| value.as_str().ok_or(CODEX_PATCH_INVALID))
        .transpose()?
        .unwrap_or_default()
        .trim();
    let rows = support::codex_models(&app.current().doc);
    let matches = rows
        .iter()
        .filter(|row| row["model"].as_str() == Some(model))
        .filter(|row| provider.is_empty() || row["provider"].as_str() == Some(provider))
        .filter(|row| deployment.is_empty() || row["deployment_id"].as_str() == Some(deployment))
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err((
            "invalid_action",
            "Select one current LiteLLM provider and model",
        ));
    }
    let selected = matches[0];
    let parsed = toml::from_str::<toml::Table>(text).map_err(|_| CODEX_PATCH_INVALID)?;
    let current_provider = parsed
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let provider_exists = !current_provider.is_empty()
        && crate::codex_toml::has_table_section(text, &["model_providers", current_provider]);
    let provider_id =
        if current_provider.is_empty() || current_provider == "openai" || !provider_exists {
            "young-router"
        } else {
            current_provider
        }
        .to_owned();
    let mut result = crate::codex_toml::set_top_level_values(
        text,
        &[
            ("model_provider", toml::Value::String(provider_id.clone())),
            (
                "model",
                toml::Value::String(selected["model"].as_str().unwrap_or(model).to_owned()),
            ),
            (
                "cli_auth_credentials_store",
                toml::Value::String("file".to_owned()),
            ),
        ],
    )
    .map_err(codex_edit_failure)?;
    let provider_path = ["model_providers", provider_id.as_str()];
    let name = if selected["supports_responses_compaction"].as_bool() == Some(true) {
        "OpenAI"
    } else {
        "Mothaw"
    };
    result = codex_text_set_table(
        &result,
        &provider_path,
        "name",
        &toml::Value::String(name.to_owned()),
    )?;
    let endpoint = app.proxy_endpoint.lock().unwrap().clone();
    result = codex_text_set_table(
        &result,
        &provider_path,
        "base_url",
        &toml::Value::String(endpoint),
    )?;
    result = Documents::codex_local_catalog(app, &parsed, &result, &provider_path)?;
    result = codex_text_set_table(
        &result,
        &provider_path,
        "wire_api",
        &toml::Value::String("responses".to_owned()),
    )?;
    result = codex_text_remove_provider_auth(&result, &provider_path);
    result = crate::codex_toml::remove_table_value(&result, &provider_path, "env_key");
    result =
        crate::codex_toml::remove_table_value(&result, &provider_path, "experimental_bearer_token");
    result = codex_text_set_table(
        &result,
        &provider_path,
        "requires_openai_auth",
        &toml::Value::Boolean(true),
    )?;
    result = codex_text_set_table(
        &result,
        &provider_path,
        "supports_standalone_web_search",
        &toml::Value::Boolean(true),
    )?;
    result = crate::codex_toml::set_top_level_value(
        &result,
        "web_search",
        &toml::Value::String("live".to_owned()),
    )
    .map_err(codex_edit_failure)?;
    result = codex_remove_legacy_forced_token_budget(
        &result,
        &app.file,
        &crate::activity::codex_home(&app.home),
    );
    let key = local_api_key(&app.current().doc).ok_or(LOCAL_KEY_UNAVAILABLE)?;
    let auth = auth.as_object_mut().ok_or(CODEX_PATCH_INVALID)?;
    let changed = auth.get("OPENAI_API_KEY").and_then(Value::as_str) != Some(key.as_str());
    auth.insert("OPENAI_API_KEY".to_owned(), key.into());
    Ok((result, changed))
}

fn codex_text_provider_row(text: &str, provider_id: &str) -> Result<Option<toml::Table>, Failure> {
    let parsed = toml::from_str::<toml::Table>(text).map_err(|_| CODEX_PATCH_INVALID)?;
    Ok(parsed
        .get("model_providers")
        .and_then(toml::Value::as_table)
        .and_then(|providers| providers.get(provider_id))
        .and_then(toml::Value::as_table)
        .cloned())
}

fn codex_text_remove_provider_auth(text: &str, path: &[&str]) -> String {
    let text = crate::codex_toml::remove_table_value(text, path, "auth");
    let mut auth_path = path.to_vec();
    auth_path.push("auth");
    crate::codex_toml::remove_table(&text, &auth_path)
}

fn codex_text_apply_provider_auth_command(
    text: &str,
    path: &[&str],
    value: &Value,
) -> Result<String, Failure> {
    if value.is_null() || value.as_str() == Some("") {
        return Ok(codex_text_remove_provider_auth(text, path));
    }
    let Value::String(command) = value else {
        return Err((
            "invalid_action",
            "provider auth_command must be a non-empty single-line string or null",
        ));
    };
    if command.trim().is_empty() || command.contains(['\n', '\r']) {
        return Err((
            "invalid_action",
            "provider auth_command must be a non-empty single-line string or null",
        ));
    }
    let mut result = codex_text_remove_provider_auth(text, path);
    result = crate::codex_toml::remove_table_value(&result, path, "env_key");
    result = crate::codex_toml::remove_table_value(&result, path, "experimental_bearer_token");
    result = crate::codex_toml::remove_table_value(&result, path, "requires_openai_auth");
    let auth = toml::Value::Table(
        [(
            "command".to_owned(),
            toml::Value::String(command.trim().to_owned()),
        )]
        .into_iter()
        .collect(),
    );
    codex_text_set_table(&result, path, "auth", &auth)
}

fn codex_text_apply_provider_auth_mode(
    text: &str,
    path: &[&str],
    provider_id: &str,
    mode: &Value,
    item: &serde_json::Map<String, Value>,
    command_string_already_applied: bool,
) -> Result<String, Failure> {
    let Some(mode) = mode.as_str() else {
        return Err((
            "invalid_action",
            "provider auth_mode must be none, env_key, openai_auth, command, or bearer",
        ));
    };
    if !matches!(
        mode,
        "none" | "env_key" | "openai_auth" | "command" | "bearer"
    ) {
        return Err((
            "invalid_action",
            "provider auth_mode must be none, env_key, openai_auth, command, or bearer",
        ));
    }
    let mut result = text.to_owned();
    if !command_string_already_applied && let Some(auth_command) = item.get("auth_command") {
        result = match auth_command {
            Value::Null => codex_text_remove_provider_auth(&result, path),
            Value::String(_) => {
                codex_text_apply_provider_auth_command(&result, path, auth_command)?
            }
            Value::Object(command) => {
                if !command
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| !command.trim().is_empty())
                {
                    return Err((
                        "invalid_action",
                        "provider auth_command.command must be a non-empty string",
                    ));
                }
                let value = serde_json::from_value::<toml::Value>(auth_command.clone())
                    .map_err(|_| CODEX_PATCH_INVALID)?;
                codex_text_set_table(&result, path, "auth", &value)?
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    match mode {
        "none" => {
            result = codex_text_remove_provider_auth(&result, path);
            result = crate::codex_toml::remove_table_value(&result, path, "env_key");
            result =
                crate::codex_toml::remove_table_value(&result, path, "experimental_bearer_token");
            result = crate::codex_toml::remove_table_value(&result, path, "requires_openai_auth");
        }
        "env_key" => {
            result = codex_text_remove_provider_auth(&result, path);
            result =
                crate::codex_toml::remove_table_value(&result, path, "experimental_bearer_token");
            result = crate::codex_toml::remove_table_value(&result, path, "requires_openai_auth");
        }
        "openai_auth" => {
            result = codex_text_remove_provider_auth(&result, path);
            result = crate::codex_toml::remove_table_value(&result, path, "env_key");
            result =
                crate::codex_toml::remove_table_value(&result, path, "experimental_bearer_token");
            result = codex_text_set_table(
                &result,
                path,
                "requires_openai_auth",
                &toml::Value::Boolean(true),
            )?;
        }
        "command" => {
            result = crate::codex_toml::remove_table_value(&result, path, "env_key");
            result =
                crate::codex_toml::remove_table_value(&result, path, "experimental_bearer_token");
            result = crate::codex_toml::remove_table_value(&result, path, "requires_openai_auth");
            let provider = codex_text_provider_row(&result, provider_id)?;
            if !provider.is_some_and(|provider| provider.contains_key("auth")) {
                return Err(("invalid_action", "provider command auth needs auth_command"));
            }
        }
        "bearer" => {
            result = codex_text_remove_provider_auth(&result, path);
            result = crate::codex_toml::remove_table_value(&result, path, "env_key");
            result = crate::codex_toml::remove_table_value(&result, path, "requires_openai_auth");
            let provider = codex_text_provider_row(&result, provider_id)?;
            if !provider
                .and_then(|provider| provider.get("experimental_bearer_token").cloned())
                .is_some_and(|value| support::python_truthy_toml(&value))
            {
                return Err((
                    "invalid_action",
                    "provider bearer auth must be entered in raw TOML",
                ));
            }
        }
        _ => unreachable!(),
    }
    Ok(result)
}

fn codex_text_apply_provider_patch(text: &str, value: &Value) -> Result<String, Failure> {
    let entries = value.as_array().ok_or(CODEX_PATCH_INVALID)?;
    let mut result = text.to_owned();
    for entry in entries {
        let entry = entry.as_object().ok_or(CODEX_PATCH_INVALID)?;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.contains(['\n', '\r']))
            .ok_or(CODEX_PATCH_INVALID)?;
        if ["openai", "amazon-bedrock", "ollama", "lmstudio"]
            .iter()
            .any(|reserved| id.eq_ignore_ascii_case(reserved))
        {
            return Err(CODEX_PATCH_INVALID);
        }
        let path = ["model_providers", id];
        if entry.get("delete").and_then(Value::as_bool) == Some(true) {
            result = crate::codex_toml::remove_table(&result, &path);
            continue;
        }
        let existing = codex_text_provider_row(&result, id)?;
        for key in [
            "name",
            "base_url",
            "wire_api",
            "model_catalog_url",
            "env_key",
        ] {
            if let Some(value) = entry.get(key) {
                result = codex_text_patch_optional_string(&result, Some(&path), key, value)?;
            }
        }
        for key in ["requires_openai_auth", "supports_standalone_web_search"] {
            if let Some(value) = entry.get(key) {
                result = codex_text_patch_optional_bool(&result, Some(&path), key, value)?;
            }
        }
        let auth_mode = entry.get("auth_mode");
        let retain_bearer = auth_mode.and_then(Value::as_str) == Some("bearer")
            && matches!(entry.get("auth_command"), None | Some(Value::Null));
        let command_string_already_applied =
            entry.get("auth_command").is_some_and(Value::is_string) && !retain_bearer;
        if let Some(auth_command) = entry.get("auth_command")
            && !retain_bearer
        {
            result = codex_text_apply_provider_auth_command(&result, &path, auth_command)?;
        } else if retain_bearer
            && !existing
                .as_ref()
                .and_then(|provider| provider.get("experimental_bearer_token"))
                .is_some_and(support::python_truthy_toml)
        {
            return Err((
                "invalid_action",
                "provider bearer auth must be entered in raw TOML",
            ));
        }
        if let Some(auth_mode) = auth_mode
            && !retain_bearer
        {
            result = codex_text_apply_provider_auth_mode(
                &result,
                &path,
                id,
                auth_mode,
                entry,
                command_string_already_applied,
            )?;
        }
    }
    Ok(result)
}

fn codex_text_apply_direct_connection_patch(text: &str, value: &Value) -> Result<String, Failure> {
    let connection = value.as_object().ok_or(CODEX_PATCH_INVALID)?;
    if connection
        .keys()
        .any(|key| !matches!(key.as_str(), "provider" | "base_url"))
    {
        return Err(CODEX_PATCH_INVALID);
    }
    let provider = connection
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .ok_or(CODEX_PATCH_INVALID)?;
    let base_url = connection.get("base_url").ok_or(CODEX_PATCH_INVALID)?;
    if provider == "openai" {
        return codex_text_patch_optional_string(text, None, "openai_base_url", base_url);
    }
    if ["amazon-bedrock", "ollama", "lmstudio"].contains(&provider) {
        return Err((
            "invalid_action",
            "The selected built-in provider does not use an editable endpoint URL",
        ));
    }
    let path = ["model_providers", provider];
    if !crate::codex_toml::has_table_section(text, &path) {
        return Err((
            "invalid_action",
            "Selected custom provider must be defined before changing its endpoint URL",
        ));
    }
    codex_text_patch_optional_string(text, Some(&path), "base_url", base_url)
}

fn codex_desired_entry_ids(entries: &Value) -> Result<BTreeSet<String>, Failure> {
    let entries = entries.as_array().ok_or(CODEX_PATCH_INVALID)?;
    let mut desired = BTreeSet::new();
    for entry in entries {
        let entry = entry.as_object().ok_or(CODEX_PATCH_INVALID)?;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.contains(['\n', '\r']))
            .ok_or(CODEX_PATCH_INVALID)?;
        if entry.get("delete").and_then(Value::as_bool) != Some(true) {
            desired.insert(id.to_owned());
        }
    }
    Ok(desired)
}

fn codex_text_cleanup_absent_tables(
    text: &str,
    table: &str,
    desired: &BTreeSet<String>,
    preserve_reserved: bool,
) -> Result<String, Failure> {
    let mut result = text.to_owned();
    for id in crate::codex_toml::top_level_table_keys(text, table).map_err(codex_edit_failure)? {
        if desired.contains(&id)
            || preserve_reserved
                && ["openai", "amazon-bedrock", "ollama", "lmstudio"]
                    .iter()
                    .any(|reserved| id.eq_ignore_ascii_case(reserved))
        {
            continue;
        }
        result = crate::codex_toml::remove_table(&result, &[table, id.as_str()]);
    }
    Ok(result)
}

fn apply_codex_structured_patch_text(
    app: &App,
    config_text: &str,
    auth_text: &str,
    payload: &Value,
) -> Result<(String, String, toml::Table, Value), Failure> {
    toml::from_str::<toml::Table>(config_text).map_err(|_| CODEX_PATCH_INVALID)?;
    let mut updated_auth = if auth_text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(auth_text).map_err(|_| CODEX_PATCH_INVALID)?
    };
    if !updated_auth.is_object() {
        return Err(CODEX_PATCH_INVALID);
    }
    let patch = payload.as_object().ok_or(CODEX_PATCH_INVALID)?;
    let mut result = config_text.to_owned();
    let mut auth_changed = false;

    if let Some(selection) = patch.get("litellm_model") {
        let (updated, changed) =
            codex_text_apply_model_selection(app, &result, &mut updated_auth, selection)?;
        result = updated;
        auth_changed |= changed;
    }
    if let Some(providers) = patch.get("providers") {
        result = codex_text_apply_provider_patch(&result, providers)?;
    }
    if let Some(connection) = patch.get("direct_connection") {
        result = codex_text_apply_direct_connection_patch(&result, connection)?;
    }
    for key in CODEX_CORE_SCALAR_KEYS {
        let Some(value) = patch.get(*key) else {
            continue;
        };
        if value.is_null() {
            result = crate::codex_toml::remove_top_level_value(&result, key);
            continue;
        }
        if matches!(
            *key,
            "model_context_window" | "model_auto_compact_token_limit" | "tool_output_token_limit"
        ) {
            result = match codex_advanced_integer(value)? {
                Some(number) => crate::codex_toml::set_top_level_value(
                    &result,
                    key,
                    &toml::Value::Integer(number),
                )
                .map_err(codex_edit_failure)?,
                None => crate::codex_toml::remove_top_level_value(&result, key),
            };
            continue;
        }
        let rendered = toml_patch_scalar(value)?;
        result = crate::codex_toml::set_top_level_value(&result, key, &rendered)
            .map_err(codex_edit_failure)?;
    }
    if let Some(api_key) = patch.get("api_key") {
        let auth = updated_auth.as_object_mut().ok_or(CODEX_PATCH_INVALID)?;
        auth_changed |= match api_key {
            Value::Null => auth.remove("OPENAI_API_KEY").is_some(),
            Value::String(value) if value.is_empty() => auth.remove("OPENAI_API_KEY").is_some(),
            Value::String(value) if !value.contains(['\n', '\r']) => {
                let changed =
                    auth.get("OPENAI_API_KEY").and_then(Value::as_str) != Some(value.as_str());
                auth.insert("OPENAI_API_KEY".to_owned(), value.clone().into());
                changed
            }
            _ => return Err(CODEX_PATCH_INVALID),
        };
    }
    if let Some(features) = patch.get("features") {
        result = codex_text_apply_features_patch(&result, features)?;
    }
    if let Some(permissions) = patch.get("permissions") {
        result = codex_text_apply_permissions_patch(&result, permissions)?;
    }
    if let Some(servers) = patch.get("mcp_servers") {
        result = codex_text_apply_mcp_patch(&result, servers)?;
    }
    if let Some(plugins) = patch.get("plugins") {
        result = codex_text_apply_enabled_entries_patch(&result, "plugins", plugins)?;
    }
    if let Some(apps) = patch.get("apps") {
        result = codex_text_apply_enabled_entries_patch(&result, "apps", apps)?;
    }
    if let Some(agents) = patch.get("agents") {
        result = codex_text_apply_agents_patch(&result, agents)?;
    }
    if let Some(advanced) = patch.get("advanced") {
        result =
            codex_text_apply_advanced_patch(&result, advanced, patch.contains_key("file_opener"))?;
    }

    if let Some(providers) = patch.get("providers") {
        let desired = codex_desired_entry_ids(providers)?;
        result = codex_text_cleanup_absent_tables(&result, "model_providers", &desired, true)?;
    }
    if let Some(servers) = patch.get("mcp_servers") {
        let desired = codex_desired_entry_ids(servers)?;
        result = codex_text_cleanup_absent_tables(&result, "mcp_servers", &desired, false)?;
    }
    if let Some(plugins) = patch.get("plugins") {
        let desired = codex_desired_entry_ids(plugins)?;
        result = codex_text_cleanup_absent_tables(&result, "plugins", &desired, false)?;
    }

    let parsed = toml::from_str::<toml::Table>(&result).map_err(|_| CODEX_PATCH_INVALID)?;
    let next_auth_text = if auth_changed {
        serde_json::to_string_pretty(&updated_auth).map_err(|_| CODEX_PATCH_INVALID)? + "\n"
    } else {
        auth_text.to_owned()
    };
    Ok((result, next_auth_text, parsed, updated_auth))
}

fn apply_codex_feature_switch(
    app: &App,
    config: &mut toml::Table,
    feature: &str,
    enabled: bool,
) -> Result<(), Failure> {
    let (feature_plugins, runtime_id) = installed_surface_plugins(&app.home)?;
    if feature_plugins.is_empty() {
        if enabled {
            return Err((
                "invalid_action",
                "Codex did not declare the requested desktop surface",
            ));
        }
        codex_table_mut(config, "features")?
            .insert(feature.to_owned(), toml::Value::Boolean(false));
        return Ok(());
    }
    if !feature_plugins.contains_key(feature) {
        return if enabled {
            Err((
                "invalid_action",
                "Codex did not declare the requested desktop surface",
            ))
        } else {
            Ok(())
        };
    }

    let features = config.get("features").and_then(toml::Value::as_table);
    let plugin_rows = config.get("plugins").and_then(toml::Value::as_table);
    let plugin_state = |plugin_id: &str| -> Option<bool> {
        plugin_rows
            .and_then(|plugins| plugins.get(plugin_id))
            .and_then(toml::Value::as_table)
            .and_then(|row| row.get("enabled"))
            .and_then(toml::Value::as_bool)
    };
    let feature_state = |name: &str| -> Option<bool> {
        if name == feature {
            Some(enabled)
        } else {
            features
                .and_then(|features| features.get(name))
                .and_then(toml::Value::as_bool)
        }
    };

    let mut desired_plugins: HashMap<String, bool> = HashMap::new();
    for (candidate, plugin_id) in &feature_plugins {
        desired_plugins.insert(
            plugin_id.clone(),
            plugin_state(plugin_id) == Some(true) || candidate == feature,
        );
    }
    for (candidate, plugin_id) in &feature_plugins {
        match feature_state(candidate) {
            Some(true) => {
                desired_plugins.insert(plugin_id.clone(), true);
            }
            Some(false) => {
                desired_plugins.insert(plugin_id.clone(), false);
            }
            None => {}
        }
    }
    let explicit: Vec<Option<bool>> = feature_plugins
        .keys()
        .map(|candidate| feature_state(candidate))
        .collect();
    let desired_runtime = if explicit.iter().any(|state| *state == Some(true)) {
        Some(true)
    } else if !explicit.is_empty() && explicit.iter().all(|state| *state == Some(false)) {
        Some(false)
    } else {
        runtime_id.as_deref().and_then(plugin_state)
    };

    let mut install = desired_plugins
        .iter()
        .filter(|(plugin_id, desired)| **desired && plugin_state(plugin_id) != Some(true))
        .map(|(plugin_id, _)| plugin_id.clone())
        .collect::<Vec<_>>();
    if let Some(runtime_id) = &runtime_id
        && desired_runtime == Some(true)
        && plugin_state(runtime_id) != Some(true)
    {
        install.push(runtime_id.clone());
    }
    install.sort();
    install.dedup();
    install_codex_plugins(&app.home, &install)?;

    let mut plugin_patch = desired_plugins
        .iter()
        .filter(|(plugin_id, desired)| {
            (**desired && plugin_state(plugin_id) != Some(true))
                || (!**desired && plugin_state(plugin_id) == Some(true))
        })
        .map(|(plugin_id, desired)| (plugin_id.clone(), *desired))
        .collect::<Vec<_>>();
    if let Some(runtime_id) = &runtime_id
        && let Some(desired) = desired_runtime
        && plugin_state(runtime_id) != Some(desired)
    {
        plugin_patch.push((runtime_id.clone(), desired));
    }
    plugin_patch.sort_by(|a, b| a.0.cmp(&b.0));
    if !plugin_patch.is_empty() {
        let plugins = codex_table_mut(config, "plugins")?;
        for (plugin_id, enabled) in plugin_patch {
            if !plugins.contains_key(&plugin_id) {
                plugins.insert(plugin_id.clone(), toml::Value::Table(toml::Table::new()));
            }
            let row = plugins
                .get_mut(&plugin_id)
                .and_then(toml::Value::as_table_mut)
                .ok_or(CODEX_PATCH_INVALID)?;
            row.insert("enabled".to_owned(), toml::Value::Boolean(enabled));
        }
    }
    codex_table_mut(config, "features")?.insert(feature.to_owned(), toml::Value::Boolean(enabled));
    Ok(())
}

fn installed_surface_feature_keys(home: &Path) -> Vec<String> {
    let codex_home = crate::activity::codex_home(home);
    let mut paths = Vec::new();
    if let Ok(groups) = fs::read_dir(codex_home.join("plugins/cache/openai-bundled")) {
        for group in groups.flatten() {
            let Ok(plugins) = fs::read_dir(group.path()) else {
                continue;
            };
            for plugin in plugins.flatten() {
                let path = plugin.path().join(".mcp.json");
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    let mut resources = Vec::new();
    if let Some(user_home) = std::env::var_os("HOME").map(PathBuf::from) {
        resources.push(user_home.join("Applications/ChatGPT.app/Contents/Resources"));
        resources.push(user_home.join("Applications/Codex.app/Contents/Resources"));
    }
    resources.insert(
        0,
        PathBuf::from("/Applications/Codex.app/Contents/Resources"),
    );
    resources.insert(
        0,
        PathBuf::from("/Applications/ChatGPT.app/Contents/Resources"),
    );
    for resources in resources {
        let marketplace = resources
            .join("plugins/openai-bundled")
            .join(".agents/plugins/marketplace.json");
        if !marketplace.is_file() {
            continue;
        }
        let payload = fs::read_to_string(&marketplace)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or_else(|| json!({}));
        for item in payload["plugins"].as_array().into_iter().flatten() {
            if let Some(relative) = item["source"]["path"].as_str() {
                paths.push(
                    resources
                        .join("plugins/openai-bundled")
                        .join(relative)
                        .join(".mcp.json"),
                );
            }
        }
    }
    for path in paths {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(keys) = surface_feature_keys_from_mcp(&payload) {
            return keys;
        }
    }
    Vec::new()
}

fn codex_snapshot_features_with_installed(config: &toml::Table, home: &Path) -> Value {
    let mut features = codex_snapshot_features(config);
    if let Some(features) = features.as_object_mut() {
        for key in installed_surface_feature_keys(home) {
            features.entry(key).or_insert(Value::Null);
        }
    }
    features
}

fn codex_standalone_search_enabled(config: &toml::Table) -> bool {
    let Some(provider) = config
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
    else {
        return false;
    };
    config
        .get("model_providers")
        .and_then(toml::Value::as_table)
        .and_then(|providers| providers.get(provider))
        .and_then(toml::Value::as_table)
        .and_then(|row| row.get("supports_standalone_web_search"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

fn codex_provider_auth_mode_value(provider: &toml::Table) -> &'static str {
    if provider.contains_key("auth") {
        "command"
    } else if provider
        .get("requires_openai_auth")
        .and_then(toml::Value::as_bool)
        == Some(true)
    {
        "openai_auth"
    } else if provider
        .get("experimental_bearer_token")
        .is_some_and(support::python_truthy_toml)
    {
        "bearer"
    } else if provider
        .get("env_key")
        .is_some_and(support::python_truthy_toml)
    {
        "env_key"
    } else {
        "none"
    }
}

fn codex_api_key_presence(auth: &Value) -> Value {
    match auth.get("OPENAI_API_KEY").and_then(Value::as_str) {
        Some(value) if !value.is_empty() => Value::String("configured".to_owned()),
        _ => Value::String(String::new()),
    }
}

fn codex_structured_snapshot(config: &toml::Table, features: Value, auth: &Value) -> Value {
    let mut structured = serde_json::Map::new();
    for key in CODEX_CORE_SCALAR_KEYS {
        let value = match config.get(*key) {
            Some(toml::Value::String(value)) => Value::String(value.clone()),
            Some(toml::Value::Integer(value))
                if matches!(
                    *key,
                    "model_context_window"
                        | "model_auto_compact_token_limit"
                        | "tool_output_token_limit"
                ) =>
            {
                Value::String(value.to_string())
            }
            Some(toml::Value::Integer(value)) => Value::from(*value),
            Some(toml::Value::Float(value)) => json!(value),
            Some(toml::Value::Boolean(value))
                if matches!(
                    *key,
                    "model_context_window"
                        | "model_auto_compact_token_limit"
                        | "tool_output_token_limit"
                ) =>
            {
                Value::String(if *value { "True" } else { "False" }.to_owned())
            }
            Some(toml::Value::Boolean(value)) => Value::Bool(*value),
            _ => Value::Null,
        };
        structured.insert((*key).to_owned(), value);
    }
    structured.insert("api_key".to_owned(), codex_api_key_presence(auth));
    structured.insert("features".to_owned(), features);
    let sandbox = config
        .get("sandbox_workspace_write")
        .and_then(toml::Value::as_table);
    let uses_sandbox =
        config.contains_key("sandbox_mode") || config.contains_key("sandbox_workspace_write");
    let uses_profile = config.contains_key("default_permissions");
    let permission_mode = match (uses_sandbox, uses_profile) {
        (true, true) => "mixed",
        (false, true) => "profile",
        (true, false) => "legacy",
        (false, false) => "unset",
    };
    let approval_policy = config
        .get("approval_policy")
        .map(|value| serde_json::to_value(value).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let writable_roots = sandbox
        .and_then(|sandbox| sandbox.get("writable_roots"))
        .and_then(toml::Value::as_array)
        .and_then(|roots| {
            roots
                .iter()
                .map(|root| root.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .map(|roots| Value::Array(roots.into_iter().map(Value::String).collect()))
        .unwrap_or(Value::Null);
    structured.insert(
        "permissions".to_owned(),
        json!({
            "mode": permission_mode,
            "sandbox_mode": config.get("sandbox_mode").and_then(toml::Value::as_str),
            "approval_policy": approval_policy,
            "approvals_reviewer": config.get("approvals_reviewer").and_then(toml::Value::as_str),
            "default_permissions": config.get("default_permissions").and_then(toml::Value::as_str),
            "network_access": sandbox
                .and_then(|sandbox| sandbox.get("network_access"))
                .and_then(toml::Value::as_bool),
            "writable_roots": writable_roots,
        }),
    );
    let mut providers = Vec::new();
    if let Some(rows) = config
        .get("model_providers")
        .and_then(toml::Value::as_table)
    {
        let mut ids = rows.keys().cloned().collect::<Vec<_>>();
        ids.sort();
        for id in ids {
            if ["openai", "amazon-bedrock", "ollama", "lmstudio"]
                .iter()
                .any(|reserved| id.eq_ignore_ascii_case(reserved))
            {
                continue;
            }
            let Some(provider) = rows.get(&id).and_then(toml::Value::as_table) else {
                continue;
            };
            let auth_command = provider
                .get("auth")
                .and_then(toml::Value::as_table)
                .and_then(|auth| auth.get("command"))
                .and_then(toml::Value::as_str);
            providers.push(json!({
                "id": id,
                "name": provider.get("name").and_then(toml::Value::as_str).unwrap_or(""),
                "base_url": provider.get("base_url").and_then(toml::Value::as_str).unwrap_or(""),
                "model_catalog_url": provider.get("model_catalog_url").and_then(toml::Value::as_str).unwrap_or(""),
                "wire_api": provider.get("wire_api").and_then(toml::Value::as_str).filter(|value| !value.is_empty()).unwrap_or("responses"),
                "env_key": provider.get("env_key").and_then(toml::Value::as_str).unwrap_or(""),
                "requires_openai_auth": provider.get("requires_openai_auth").and_then(toml::Value::as_bool).unwrap_or(false),
                "supports_standalone_web_search": provider.get("supports_standalone_web_search").and_then(toml::Value::as_bool),
                "auth_mode": codex_provider_auth_mode_value(provider),
                "auth_command": auth_command,
            }));
        }
    }
    structured.insert("providers".to_owned(), Value::Array(providers));
    for (source, output) in [("plugins", "plugins"), ("apps", "apps")] {
        let mut rows = Vec::new();
        if let Some(entries) = config.get(source).and_then(toml::Value::as_table) {
            let mut ids = entries.keys().cloned().collect::<Vec<_>>();
            ids.sort();
            for id in ids {
                let Some(entry) = entries.get(&id).and_then(toml::Value::as_table) else {
                    continue;
                };
                rows.push(json!({
                    "id": id,
                    "enabled": entry.get("enabled").and_then(toml::Value::as_bool),
                }));
            }
        }
        structured.insert(output.to_owned(), Value::Array(rows));
    }
    let mut servers = Vec::new();
    if let Some(entries) = config.get("mcp_servers").and_then(toml::Value::as_table) {
        let mut ids = entries.keys().cloned().collect::<Vec<_>>();
        ids.sort();
        for id in ids {
            let Some(server) = entries.get(&id).and_then(toml::Value::as_table) else {
                continue;
            };
            let command_present = server
                .get("command")
                .is_some_and(support::python_truthy_toml);
            let url_present = server.get("url").is_some_and(support::python_truthy_toml);
            let transport = if command_present && url_present {
                "invalid"
            } else if command_present {
                "stdio"
            } else if url_present {
                "http"
            } else {
                "unknown"
            };
            servers.push(json!({
                "id": id,
                "enabled": server.get("enabled").and_then(toml::Value::as_bool),
                "required": server.get("required").and_then(toml::Value::as_bool),
                "transport": transport,
                "command": server.get("command").and_then(toml::Value::as_str).unwrap_or(""),
                "url": server.get("url").and_then(toml::Value::as_str).unwrap_or(""),
                "args": server.get("args").and_then(toml::Value::as_array).map(|args| args.iter().filter_map(toml::Value::as_str).collect::<Vec<_>>()).unwrap_or_default(),
                "env": server.get("env").and_then(toml::Value::as_table).map(|env| env.iter().filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), Value::String(value.to_owned())))).collect::<serde_json::Map<String, Value>>()).unwrap_or_default(),
            }));
        }
    }
    structured.insert("mcp_servers".to_owned(), Value::Array(servers));
    let agents = config.get("agents").and_then(toml::Value::as_table);
    let agents_value = agents
        .map(|agents| serde_json::to_value(agents).unwrap_or_else(|_| json!({})))
        .unwrap_or_else(|| json!({}));
    structured.insert("agents".to_owned(), agents_value);
    let mut skills = config
        .get("skills")
        .and_then(toml::Value::as_table)
        .map(|skills| skills.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    skills.sort();
    structured.insert("skills".to_owned(), json!(skills));
    let shell_policy = config
        .get("shell_environment_policy")
        .and_then(toml::Value::as_table);
    let history = config.get("history").and_then(toml::Value::as_table);
    let agent_integer = |key: &str| {
        agents
            .and_then(|agents| agents.get(key))
            .map(|value| match value {
                toml::Value::Integer(value) => Value::String(value.to_string()),
                toml::Value::Boolean(true) => Value::String("True".into()),
                toml::Value::Boolean(false) => Value::String("False".into()),
                _ => Value::Null,
            })
            .unwrap_or(Value::Null)
    };
    structured.insert(
        "advanced".to_owned(),
        json!({
            "shell_environment_inherit": shell_policy
                .and_then(|policy| policy.get("inherit"))
                .and_then(toml::Value::as_str),
            "history_persistence": history
                .and_then(|history| history.get("persistence"))
                .and_then(toml::Value::as_str),
            "agents_max_threads": agent_integer("max_threads"),
            "agents_max_depth": agent_integer("max_depth"),
            "mcp_oauth_credentials_store": config
                .get("mcp_oauth_credentials_store")
                .and_then(toml::Value::as_str),
        }),
    );
    crate::activity::safe_public_value(&Value::Object(structured))
}

const IMAGE_CONTEXT_SERVER_ID: &str = "image_context";
const LEGACY_IMAGE_CONTEXT_SERVER_ID: &str = "young_router_image_context";

fn mcp_server_entries(config: &Value) -> Vec<Value> {
    match config.get("mcp_servers") {
        Some(Value::Object(servers)) => servers
            .iter()
            .filter(|(_, value)| value.is_object())
            .map(|(id, value)| {
                let mut entry = value.clone();
                entry["id"] = json!(id);
                entry
            })
            .collect(),
        Some(Value::Array(servers)) => servers
            .iter()
            .filter(|item| {
                item.as_object().is_some_and(|object| {
                    object
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty())
                })
            })
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

fn mcp_server_has_command(config: &Value, id: &str) -> bool {
    mcp_server_entries(config).iter().any(|entry| {
        entry["id"] == id
            && entry["command"]
                .as_str()
                .is_some_and(|command| !command.trim().is_empty())
    })
}

fn image_context_mcp_registered(config: &Value) -> bool {
    mcp_server_has_command(config, IMAGE_CONTEXT_SERVER_ID)
        || mcp_server_has_command(config, LEGACY_IMAGE_CONTEXT_SERVER_ID)
}

fn legacy_image_context_entry_present(config: &Value) -> bool {
    mcp_server_entries(config)
        .iter()
        .any(|entry| entry["id"] == LEGACY_IMAGE_CONTEXT_SERVER_ID)
}

/// Apply the complete `mcp_servers` patch without touching the user's other
/// servers. TOML tables keep each retained server's original fields intact.
fn apply_image_context_mcp_patch(
    config: &mut toml::Table,
    enabled: bool,
    command: &str,
    args: &[String],
    python_path: &str,
) -> bool {
    let before = config.clone();
    let mut servers = config
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    servers.remove(IMAGE_CONTEXT_SERVER_ID);
    servers.remove(LEGACY_IMAGE_CONTEXT_SERVER_ID);
    if enabled {
        let mut entry = toml::Table::new();
        entry.insert("command".into(), command.to_owned().into());
        entry.insert(
            "args".into(),
            toml::Value::Array(args.iter().cloned().map(toml::Value::String).collect()),
        );
        entry.insert("transport".into(), "stdio".into());
        entry.insert("required".into(), toml::Value::Boolean(false));
        if !python_path.is_empty() {
            let mut env = toml::Table::new();
            env.insert("PYTHONPATH".into(), python_path.into());
            entry.insert("env".into(), toml::Value::Table(env));
        }
        servers.insert(IMAGE_CONTEXT_SERVER_ID.into(), toml::Value::Table(entry));
    }
    if servers.is_empty() {
        config.remove("mcp_servers");
    } else {
        config.insert("mcp_servers".into(), toml::Value::Table(servers));
    }
    *config != before
}

fn rust_image_context_command(app: &App) -> (String, Vec<String>) {
    let command = std::env::current_exe()
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "young-router".into());
    let root = app.runtime.parent().unwrap_or(&app.runtime);
    (
        command,
        vec![
            "image-context-mcp".into(),
            "--runtime-root".into(),
            root.to_string_lossy().into_owned(),
        ],
    )
}

fn python_scalar_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        _ => String::new(),
    }
}

fn claude_surface_snapshot(settings: &Value) -> (bool, bool, bool) {
    let env = settings.get("env");
    let nonstream = env
        .and_then(|env| env.get("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"))
        .map(python_scalar_text)
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"));
    let auto_mode = claude_auto_mode_enabled(settings);
    let auto_memory = settings.get("autoMemoryEnabled").and_then(Value::as_bool) != Some(false)
        && !env
            .and_then(|env| env.get("CLAUDE_CODE_DISABLE_AUTO_MEMORY"))
            .map(python_scalar_text)
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            });
    (nonstream, auto_mode, auto_memory)
}

fn claude_auto_mode_enabled(settings: &Value) -> bool {
    settings
        .get("disableAutoMode")
        .and_then(Value::as_str)
        .is_none_or(|value| !value.trim().eq_ignore_ascii_case("disable"))
        && settings
            .get("permissions")
            .and_then(|permissions| permissions.get("disableAutoMode"))
            .and_then(Value::as_str)
            .is_none_or(|value| !value.trim().eq_ignore_ascii_case("disable"))
}

/// Whether Mothaw's auto permission switch is on. A staged draft of Claude's
/// settings decides when the file is open in the editor; otherwise read the
/// file the client actually sees. A missing or unreadable file keeps the
/// gateway default (enabled), matching the settings snapshot.
pub(crate) fn claude_auto_mode_for_gateway(app: &App) -> bool {
    let settings = document_text(app, &Documents::default(), "claude", "settings")
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    match settings {
        Some(settings) => claude_auto_mode_enabled(&settings),
        None => true,
    }
}

fn canonical_document(domain: &str, document: &str) -> (String, String) {
    match (domain, document) {
        ("clients" | "claude", "claude_desktop_config" | "desktop") => {
            ("claude".into(), "desktop".into())
        }
        ("clients" | "claude", "claude_desktop_developer" | "developer") => {
            ("claude".into(), "developer".into())
        }
        _ => (domain.into(), document.into()),
    }
}
struct Document {
    domain: String,
    name: String,
    path: PathBuf,
    language: String,
    base: Option<String>,
    draft: Option<String>,
    revision: u64,
}
struct Editor {
    expires: std::time::Instant,
    session: String,
    id: String,
    revision: u64,
}
#[derive(Clone)]
struct PendingClaudeDesktop {
    id: String,
    path: PathBuf,
    original_path: PathBuf,
    meta_path: PathBuf,
    meta: Value,
    meta_base: Option<Vec<u8>>,
}
#[derive(Default)]
pub struct Documents {
    opened: HashMap<String, Document>,
    editors: HashMap<String, Editor>,
    direct_keys: HashMap<String, (String, String)>,
    claude_desktop_pending: Option<PendingClaudeDesktop>,
    claude_raw: Option<Value>,
    claude_baseline: Option<Vec<u8>>,
    claude_meta_baseline: Option<Vec<u8>>,
    claude_desktop_baseline: Option<Vec<u8>>,
    claude_developer_baseline: Option<Vec<u8>>,
    claude_aux_initialized: bool,
    codex_catalog_observation: Option<(Vec<String>, u32)>,
    codex_validation_issues: Vec<Value>,
}
fn disk(path: &Path) -> Result<Option<String>, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= 6 * 1024 * 1024 => {
            fs::read_to_string(path).map(Some).map_err(|_| IO)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(IO),
    }
}

fn read_regular_optional(path: &Path) -> Result<Option<String>, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= 6 * 1024 * 1024 => {
            fs::read_to_string(path).map(Some).map_err(|_| IO)
        }
        Ok(_) => Err(IO),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(IO),
    }
}

fn strict_regular_bytes(path: &Path) -> Result<Option<Vec<u8>>, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= 64 * 1024 * 1024 => {
            fs::read(path).map(Some).map_err(|_| IO)
        }
        Ok(_) => Err(IO),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(IO),
    }
}

fn update_probe_bytes(hasher: &mut Sha256, label: &[u8], bytes: Option<&[u8]>) {
    hasher.update(label);
    hasher.update([0]);
    match bytes {
        Some(bytes) => {
            hasher.update(b"present\0");
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        }
        None => hasher.update(b"missing\0"),
    }
    hasher.update([0xff]);
}

fn document_path(app: &App, domain: &str, document: &str) -> Option<PathBuf> {
    files(&app.home)
        .into_iter()
        .find(|row| row["domain"] == domain && row["document"] == document)
        .and_then(|row| row["path"].as_str().map(PathBuf::from))
}

fn claude_desktop_paths(app: &App) -> (PathBuf, Option<PathBuf>) {
    let Some(configured) = document_path(app, "claude", "desktop") else {
        return (PathBuf::new(), None);
    };
    let library = if configured
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".json") && name != "_meta.json")
    {
        configured
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    } else {
        configured
    };
    let meta = library.join("_meta.json");
    let active = fs::read(&meta)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| {
            value
                .get("appliedId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|id| valid_claude_config_id(id))
        .map(|id| library.join(format!("{id}.json")));
    (meta, active)
}

fn valid_claude_config_id(id: &str) -> bool {
    id.len() <= 128
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn client_signature(path: &Path) -> Option<(u128, u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    #[cfg(unix)]
    let inode = meta.ino();
    #[cfg(not(unix))]
    let inode = 0;
    Some((modified, meta.len(), inode))
}

fn claude_document_value(bytes: Option<&[u8]>) -> Option<Value> {
    let Some(bytes) = bytes else {
        return Some(json!({}));
    };
    let text = std::str::from_utf8(bytes).ok()?;
    if text.trim().is_empty() {
        return Some(json!({}));
    }
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(Value::is_object)
}

fn strip_plugin_fields(value: &Value) -> Value {
    let mut result = value.as_object().cloned().unwrap_or_default();
    for field in CLAUDE_PLUGIN_OWNED_FIELDS {
        result.remove(field);
    }
    Value::Object(result)
}

fn claude_names_plugin(value: &Value) -> bool {
    value.as_object().is_some_and(|plugins| {
        plugins.iter().any(|(name, enabled)| {
            name.contains("model-list-plugin") && enabled == &Value::Bool(true)
        })
    })
}

fn claude_plugin_target_enabled(app: &App) -> bool {
    let configured = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let path = configured("MODEL_LIST_PLUGIN_CONFIG")
        .or_else(|| configured("MODEL_LIST_PLUGIN_DATA").map(|root| root.join("config.json")))
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                app.home
                    .join("Library/Application Support/model-list-plugin/config.json")
            } else if cfg!(target_os = "windows") {
                configured("APPDATA")
                    .unwrap_or_else(|| app.home.clone())
                    .join("model-list-plugin/config.json")
            } else {
                configured("XDG_CONFIG_HOME")
                    .unwrap_or_else(|| app.home.join(".config"))
                    .join("model-list-plugin/config.json")
            }
        });
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|plugin| plugin["enabled"] == true && plugin["targets"]["claude"] == true)
}

pub(crate) fn probe_disk(
    app: &App,
    docs: &Documents,
    domain: &str,
    baseline: Option<&str>,
) -> Option<(String, bool)> {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0]);
    match domain {
        "codex" => {
            let config_path = document_path(app, "codex", "config")?;
            let auth_path = document_path(app, "codex", "auth")?;
            let config = strict_regular_bytes(&config_path).ok()?;
            let auth = strict_regular_bytes(&auth_path).ok()?;
            let config = config.as_deref().unwrap_or_default();
            let auth = auth.as_deref().unwrap_or(b"{}\n");
            std::str::from_utf8(config).ok()?;
            std::str::from_utf8(auth).ok()?;
            update_probe_bytes(&mut hasher, b"config", Some(config));
            update_probe_bytes(&mut hasher, b"auth", Some(auth));
        }
        "claude" => {
            let settings_path = document_path(app, "claude", "settings")?;
            let developer_path = document_path(app, "claude", "developer")?;
            let settings = strict_regular_bytes(&settings_path).ok()?;
            let (meta_path, active_path) = claude_desktop_paths(app);
            let meta = strict_regular_bytes(&meta_path).ok()?;
            let desktop = match active_path {
                Some(path) => strict_regular_bytes(&path).ok()?,
                None => None,
            };
            let developer = strict_regular_bytes(&developer_path).ok()?;
            update_probe_bytes(&mut hasher, b"settings", settings.as_deref());
            update_probe_bytes(&mut hasher, b"desktop-meta", meta.as_deref());
            update_probe_bytes(&mut hasher, b"desktop", desktop.as_deref());
            update_probe_bytes(&mut hasher, b"developer", developer.as_deref());
            let identity = format!("{:x}", hasher.finalize());
            let changed = if docs.claude_aux_initialized {
                let settings_changed = settings != docs.claude_baseline;
                let settings_changed = settings_changed
                    && !docs.claude_plugin_only_external_change(app, settings.as_deref());
                settings_changed
                    || meta != docs.claude_meta_baseline
                    || desktop != docs.claude_desktop_baseline
                    || developer != docs.claude_developer_baseline
            } else {
                baseline != Some(identity.as_str())
            };
            return Some((identity, changed));
        }
        "antigravity" => {
            let config_path = document_path(app, "antigravity", "config")?;
            let custom_path = document_path(app, "antigravity", "custom_models")?;
            let (config, custom) = match (
                strict_regular_bytes(&config_path),
                strict_regular_bytes(&custom_path),
            ) {
                (Ok(config), Ok(custom)) => (config, custom),
                _ => {
                    let mut error = Sha256::new();
                    error.update(b"antigravity-error");
                    return Some((format!("{:x}", error.finalize()), true));
                }
            };
            update_probe_bytes(&mut hasher, b"config", config.as_deref());
            update_probe_bytes(&mut hasher, b"custom_models", custom.as_deref());
        }
        "clients" => {
            let mut rows: Vec<_> = files(&app.home)
                .into_iter()
                .filter(|row| row["domain"] == domain)
                .collect();
            rows.sort_by(|left, right| {
                left["id"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(right["id"].as_str().unwrap_or_default())
            });
            hasher.update(b"signatures\0");
            for row in rows {
                hasher.update(row["id"].as_str().unwrap_or_default().as_bytes());
                hasher.update([0]);
                match client_signature(Path::new(row["path"].as_str().unwrap_or_default())) {
                    None => hasher.update(b"none\0"),
                    Some((modified, size, inode)) => {
                        hasher.update(b"some\0");
                        hasher.update(modified.to_be_bytes());
                        hasher.update(size.to_be_bytes());
                        hasher.update(inode.to_be_bytes());
                    }
                }
                hasher.update([0xff]);
            }
        }
        _ => return None,
    }
    let identity = format!("{:x}", hasher.finalize());
    let changed = baseline != Some(identity.as_str());
    Some((identity, changed))
}

fn validate_external_row(domain: &str, document: &str, raw: &str) -> Result<(), Failure> {
    let (domain, document) = canonical_document(domain, document);
    match (domain.as_str(), document.as_str()) {
        ("codex", "config") if !raw.trim().is_empty() => {
            let config = toml::from_str::<toml::Table>(raw).map_err(|_| INVALID)?;
            if !support::codex_config_valid(&config) {
                return Err(INVALID);
            }
        }
        ("codex", "auth") | ("claude", _) if !raw.trim().is_empty() => {
            let value = serde_json::from_str::<Value>(raw)
                .ok()
                .filter(Value::is_object)
                .ok_or(INVALID)?;
            let valid = match (domain.as_str(), document.as_str()) {
                ("claude", "settings") => support::claude_settings_valid(&value),
                ("claude", "desktop") => support::claude_desktop_valid(&value),
                ("claude", "developer") => support::claude_developer_valid(&value),
                _ => true,
            };
            if !valid {
                return Err(INVALID);
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_claude_desktop_meta(app: &App) -> Result<(), Failure> {
    let (meta_path, _) = claude_desktop_paths(app);
    let Some(bytes) = strict_regular_bytes(&meta_path)? else {
        return Ok(());
    };
    let value: Value = serde_json::from_slice(&bytes)
        .ok()
        .filter(Value::is_object)
        .ok_or(INVALID)?;
    let applied = value.get("appliedId");
    match applied {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(id)) if id.is_empty() || valid_claude_config_id(id) => Ok(()),
        Some(_) => Err(INVALID),
    }
}

fn read_adoptable_optional(
    app: &App,
    domain: &str,
    document: &str,
    path: &Path,
) -> Result<Option<String>, Failure> {
    if domain == "claude" && document == "desktop" {
        let (meta_path, active_path) = claude_desktop_paths(app);
        // With no applied profile the listing names the library directory,
        // not a document the original adapter reads as a file.
        if active_path.is_none() && meta_path.parent() == Some(path) && path.is_dir() {
            return Ok(None);
        }
    }
    read_regular_optional(path)
}

pub(crate) fn adopt_external(
    docs: &mut Documents,
    app: &App,
    domain: &str,
    revision: u64,
) -> Result<(), Failure> {
    if domain == "claude"
        && let Some(pending) = docs.claude_desktop_pending.take()
        && let Some(document) = docs.opened.get_mut(&pending.id)
    {
        document.path = pending.original_path;
        document.base = None;
        document.draft = None;
    }
    let rows: Vec<_> = files(&app.home)
        .into_iter()
        .filter(|row| row["domain"] == domain)
        .collect();
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let id = row["id"].as_str().ok_or(BAD)?.to_owned();
        let document = row["document"].as_str().ok_or(BAD)?;
        let path = Path::new(row["path"].as_str().ok_or(BAD)?);
        if let Some(raw) = read_adoptable_optional(app, domain, document, path)? {
            validate_external_row(domain, document, &raw)?;
        }
        ids.push(id);
    }
    let mut changed_ids = Vec::new();
    for (id, document) in docs.opened.iter_mut() {
        if !ids.contains(id) {
            continue;
        }
        let row = rows
            .iter()
            .find(|row| row["id"].as_str() == Some(id.as_str()));
        let fresh = match row {
            Some(row) => read_adoptable_optional(
                app,
                row["domain"].as_str().unwrap_or(domain),
                row["document"].as_str().unwrap_or(&document.name),
                &document.path,
            )?,
            None => read_regular_optional(&document.path)?,
        };
        if let Some(raw) = fresh.as_deref() {
            validate_external_row(&document.domain, &document.name, raw)?;
        }
        document.base = fresh;
        document.draft = None;
        document.revision = revision;
        changed_ids.push(id.clone());
    }
    if !changed_ids.is_empty() {
        docs.editors
            .retain(|_, editor| !changed_ids.contains(&editor.id));
    }
    if domain == "claude" {
        validate_claude_desktop_meta(app)?;
        docs.refresh_claude_baseline(app);
        // Adopting an external Claude edit is this adapter's reload, and the
        // original repairs the two profile shapes reload owns.
        docs.maintain_claude_desktop_profile(app)?;
    }
    Ok(())
}

fn claude_risk_codes(settings: &Value) -> Vec<String> {
    let permissions = settings.get("permissions").and_then(Value::as_object);
    let sandbox = settings.get("sandbox").and_then(Value::as_object);
    let filesystem = sandbox
        .and_then(|sandbox| sandbox.get("filesystem"))
        .and_then(Value::as_object);
    let network = sandbox
        .and_then(|sandbox| sandbox.get("network"))
        .and_then(Value::as_object);
    let broad_file = |value: &Value| {
        value.as_str().is_some_and(|pattern| {
            matches!(
                pattern.trim().to_ascii_lowercase().as_str(),
                "*" | "**" | "/" | "/*" | "~" | "~/"
            )
        })
    };
    let broad_network = |value: &Value| {
        value.as_str().is_some_and(|pattern| {
            matches!(
                pattern.trim().to_ascii_lowercase().as_str(),
                "*" | "*.*" | "0.0.0.0/0" | "::/0"
            )
        })
    };
    let mut risks = Vec::new();
    if permissions
        .and_then(|permissions| permissions.get("defaultMode"))
        .and_then(Value::as_str)
        .is_some_and(|mode| {
            matches!(
                mode.to_ascii_lowercase().as_str(),
                "bypasspermissions" | "bypass_permissions" | "bypass"
            )
        })
    {
        risks.push("bypass_permissions".to_owned());
    }
    if filesystem
        .and_then(|filesystem| filesystem.get("allowWrite"))
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(broad_file))
    {
        risks.push("filesystem_scope_broadened".to_owned());
    }
    if network
        .and_then(|network| network.get("allowedDomains"))
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(broad_network))
    {
        risks.push("network_scope_broadened".to_owned());
    }
    if sandbox.and_then(|sandbox| sandbox.get("enabled")) == Some(&Value::Bool(false))
        || filesystem.and_then(|filesystem| filesystem.get("disabled")) == Some(&Value::Bool(true))
    {
        risks.push("sandbox_disabled".to_owned());
    }
    risks
}
fn source(app: &App, docs: &Documents, name: &str, payload: &Value) -> Result<String, Failure> {
    if let Some(raw) = payload
        .get(match name {
            "config" => "config_text",
            _ => "auth_text",
        })
        .and_then(Value::as_str)
    {
        return Ok(raw.to_owned());
    }
    let row = files(&app.home)
        .into_iter()
        .find(|row| row["domain"] == "codex" && row["document"] == name)
        .ok_or(BAD)?;
    let id = row["id"].as_str().ok_or(BAD)?;
    if let Some(doc) = docs.opened.get(id) {
        return Ok(doc
            .draft
            .clone()
            .or_else(|| doc.base.clone())
            .unwrap_or_default());
    }
    Ok(disk(Path::new(row["path"].as_str().ok_or(BAD)?))?.unwrap_or_default())
}
fn document_row(app: &App, domain: &str, name: &str) -> Option<Value> {
    let (domain, name) = canonical_document(domain, name);
    files(&app.home)
        .into_iter()
        .find(|row| row["domain"] == domain.as_str() && row["document"] == name.as_str())
}
fn document_text(
    app: &App,
    docs: &Documents,
    domain: &str,
    name: &str,
) -> Result<Option<String>, Failure> {
    let Some(row) = document_row(app, domain, name) else {
        return Ok(None);
    };
    if let Some(doc) = row["id"].as_str().and_then(|id| docs.opened.get(id)) {
        return Ok(Some(
            doc.draft
                .clone()
                .or_else(|| doc.base.clone())
                .unwrap_or_default(),
        ));
    }
    let path = Path::new(row["path"].as_str().ok_or(BAD)?);
    let (canonical_domain, canonical_name) = canonical_document(domain, name);
    if canonical_domain == "claude"
        && canonical_name == "desktop"
        && claude_desktop_paths(app).1.is_none()
    {
        return Ok(None);
    }
    disk(path)
}
fn stage_text(
    app: &App,
    docs: &mut Documents,
    domain: &str,
    name: &str,
    language: &str,
    text: &str,
    rev: u64,
) -> Result<bool, Failure> {
    let row = document_row(app, domain, name).ok_or(BAD)?;
    let (domain, name) = canonical_document(domain, name);
    let id = row["id"].as_str().ok_or(BAD)?.to_owned();
    if !docs.opened.contains_key(&id) {
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let base = disk(&path)?;
        docs.opened.insert(
            id.clone(),
            Document {
                domain,
                name,
                path,
                language: language.into(),
                base,
                draft: None,
                revision: rev,
            },
        );
    }
    let doc = docs.opened.get_mut(&id).ok_or(BAD)?;
    if !doc.valid(text) {
        return Err(INVALID);
    }
    let current = doc.draft.as_deref().or(doc.base.as_deref()).unwrap_or("");
    if current == text {
        return Ok(false);
    }
    doc.draft = Some(text.to_owned());
    doc.revision = rev + 1;
    Ok(true)
}
fn direct_url(raw: &str, required: bool, code: &'static str) -> Result<String, Failure> {
    support::direct_api_url(raw, !required)
        .map(|value| value.trim_end_matches('/').to_owned())
        .map_err(|_| {
            (
                code,
                "Enter an absolute HTTP or HTTPS URL without credentials or a fragment",
            )
        })
}
impl Document {
    fn valid(&self, raw: &str) -> bool {
        if raw.len() > 6 * 1024 * 1024 {
            return false;
        }
        let (domain, name) = canonical_document(&self.domain, &self.name);
        match self.language.as_str() {
            "json" if domain == "antigravity" => match name.as_str() {
                "config" => antigravity::config_errors(raw).is_empty(),
                "custom_models" => crate::antigravity_bridge::parse(raw).is_ok(),
                _ => false,
            },
            "json" if self.name == "opencode_config" => {
                json5::from_str::<Value>(raw).is_ok_and(|v| v.is_object())
            }
            "json" => serde_json::from_str::<Value>(raw).is_ok_and(|value| {
                value.is_object()
                    && match (domain.as_str(), name.as_str()) {
                        ("claude", "settings") => support::claude_settings_valid(&value),
                        ("claude", "desktop") => support::claude_desktop_valid(&value),
                        ("claude", "developer") => support::claude_developer_valid(&value),
                        _ => true,
                    }
            }),
            "toml" => toml::from_str::<toml::Table>(raw).is_ok_and(|config| {
                !(domain == "codex" && name == "config") || support::codex_config_valid(&config)
            }),
            // Cordis patch layers permit !!js expressions and are commonly
            // YAML sequences. The original editor checks YAML syntax only.
            // serde_yaml rejects this application-specific tag, so validate
            // the same structure with that tag removed from the parser input.
            "yaml" => serde_yaml::from_str::<Value>(&raw.replace("!!js ", " ")).is_ok(),
            "text" => true,
            _ => false,
        }
    }
    fn restore(&self) -> Result<(), Failure> {
        if let Some(base) = &self.base {
            save(&self.path, base).map_err(|_| IO)
        } else {
            fs::remove_file(&self.path).map_err(|_| IO)
        }
    }
}
type Reply = Result<(Value, bool), Failure>;
impl Documents {
    pub(crate) fn initialize(&mut self, app: &App) {
        self.refresh_claude_baseline(app);
        // The original Claude adapter reloads on construction, which repairs
        // the legacy empty inferenceModels list and retires a generated list
        // before any snapshot is served.
        let _ = self.maintain_claude_desktop_profile(app);
    }

    fn refresh_claude_baseline(&mut self, app: &App) {
        let Some(path) = document_path(app, "claude", "settings") else {
            return;
        };
        let Ok(settings) = strict_regular_bytes(&path) else {
            return;
        };
        let Some(developer_path) = document_path(app, "claude", "developer") else {
            return;
        };
        let (meta_path, active_path) = claude_desktop_paths(app);
        let Ok(meta) = strict_regular_bytes(&meta_path) else {
            return;
        };
        let desktop = match active_path {
            Some(path) => match strict_regular_bytes(&path) {
                Ok(bytes) => bytes,
                Err(_) => return,
            },
            None => None,
        };
        let Ok(developer) = strict_regular_bytes(&developer_path) else {
            return;
        };
        self.claude_raw =
            Some(claude_document_value(settings.as_deref()).unwrap_or_else(|| json!({})));
        self.claude_baseline = settings;
        self.claude_meta_baseline = meta;
        self.claude_desktop_baseline = desktop;
        self.claude_developer_baseline = developer;
        self.claude_aux_initialized = true;
    }

    fn claude_effective_settings(&self, app: &App, disk: &Value) -> Value {
        let Some(id) = document_row(app, "claude", "settings")
            .and_then(|row| row["id"].as_str().map(str::to_owned))
        else {
            return disk.clone();
        };
        let Some(document) = self.opened.get(&id) else {
            return disk.clone();
        };
        document
            .draft
            .as_deref()
            .or(document.base.as_deref())
            .and_then(|raw| claude_document_value(Some(raw.as_bytes())))
            .unwrap_or_else(|| disk.clone())
    }

    fn claude_plugin_only_external_change(&self, app: &App, current: Option<&[u8]>) -> bool {
        let Some(current) = current else {
            return false;
        };
        let Some(disk) = claude_document_value(Some(current)) else {
            return false;
        };
        let Some(raw) = self.claude_raw.as_ref() else {
            return false;
        };
        let effective = self.claude_effective_settings(app, &disk);
        self.claude_model_list_plugin_owns(app, &effective)
            && strip_plugin_fields(&disk) == strip_plugin_fields(raw)
    }

    pub(crate) fn adopt_plugin_document_write(&mut self, app: &App) -> Result<bool, Failure> {
        let Some(path) = document_path(app, "claude", "settings") else {
            return Ok(false);
        };
        let Some(bytes) = strict_regular_bytes(&path)? else {
            return Ok(false);
        };
        if self.claude_baseline.as_deref() == Some(bytes.as_slice()) {
            return Ok(false);
        }
        let Some(disk) = claude_document_value(Some(&bytes)) else {
            return Ok(false);
        };
        let Some(raw) = self.claude_raw.as_ref() else {
            return Ok(false);
        };
        if strip_plugin_fields(&disk) != strip_plugin_fields(raw) {
            return Ok(false);
        }
        let mut updated_raw = raw.clone();
        if let (Some(target), Some(source)) = (updated_raw.as_object_mut(), disk.as_object()) {
            for field in CLAUDE_PLUGIN_OWNED_FIELDS {
                match source.get(field) {
                    Some(value) => {
                        target.insert(field.to_owned(), value.clone());
                    }
                    None => {
                        target.remove(field);
                    }
                }
            }
        }
        let text = String::from_utf8(bytes.clone()).map_err(|_| INVALID)?;
        if let Some(id) = document_row(app, "claude", "settings")
            .and_then(|row| row["id"].as_str().map(str::to_owned))
            && let Some(document) = self.opened.get_mut(&id)
        {
            document.base = Some(text);
            if let Some(draft) = document
                .draft
                .as_deref()
                .and_then(|raw| claude_document_value(Some(raw.as_bytes())))
            {
                let mut merged = draft;
                if let (Some(target), Some(source)) = (merged.as_object_mut(), disk.as_object()) {
                    for field in CLAUDE_PLUGIN_OWNED_FIELDS {
                        match source.get(field) {
                            Some(value) => {
                                target.insert(field.to_owned(), value.clone());
                            }
                            None => {
                                target.remove(field);
                            }
                        }
                    }
                }
                document.draft = Some(serde_json::to_string_pretty(&merged).map_err(|_| INVALID)?);
            }
            document.revision = document.revision.saturating_add(1);
        }
        self.set_claude_settings_baseline(Some(updated_raw), bytes);
        Ok(true)
    }

    fn set_claude_settings_baseline(&mut self, raw: Option<Value>, bytes: Vec<u8>) {
        self.claude_raw = Some(raw.unwrap_or_else(|| json!({})));
        self.claude_baseline = Some(bytes);
    }

    fn merge_claude_plugin_fields_before_apply(&mut self, app: &App) -> Result<(), Failure> {
        let Some(path) = document_path(app, "claude", "settings") else {
            return Ok(());
        };
        let Some(id) = document_row(app, "claude", "settings")
            .and_then(|row| row["id"].as_str().map(str::to_owned))
        else {
            return Ok(());
        };
        let Some((base, draft_text)) = self.opened.get(&id).and_then(|document| {
            document
                .draft
                .as_ref()
                .map(|draft| (document.base.clone(), draft.clone()))
        }) else {
            return Ok(());
        };
        let current = strict_regular_bytes(&path)?;
        let Some(bytes) = current else {
            return Ok(());
        };
        let current_text = String::from_utf8(bytes.clone()).map_err(|_| INVALID)?;
        if base.as_deref() == Some(current_text.as_str()) {
            return Ok(());
        }
        let Some(disk) = claude_document_value(Some(&bytes)) else {
            return Ok(());
        };
        let Some(raw) = self.claude_raw.as_ref() else {
            return Ok(());
        };
        if strip_plugin_fields(&disk) != strip_plugin_fields(raw) {
            return Ok(());
        }
        let Some(mut merged) = claude_document_value(Some(draft_text.as_bytes())) else {
            return Ok(());
        };
        if !self.claude_model_list_plugin_owns(app, &merged) {
            return Ok(());
        }
        if let (Some(target), Some(source)) = (merged.as_object_mut(), disk.as_object()) {
            for field in CLAUDE_PLUGIN_OWNED_FIELDS {
                match source.get(field) {
                    Some(value) => {
                        target.insert(field.to_owned(), value.clone());
                    }
                    None => {
                        target.remove(field);
                    }
                }
            }
        }
        let serialized = serde_json::to_string_pretty(&merged).map_err(|_| INVALID)?;
        if let Some(document) = self.opened.get_mut(&id) {
            document.base = Some(current_text);
            document.draft = Some(serialized);
        }
        self.set_claude_settings_baseline(claude_document_value(Some(&bytes)), bytes);
        Ok(())
    }

    fn write_image_context_mcp(
        &mut self,
        app: &App,
        enabled: bool,
        command: &str,
        args: &[String],
        python_path: &str,
        rev: u64,
    ) -> Result<bool, Failure> {
        let row = document_row(app, "codex", "config").ok_or(BAD)?;
        let id = row["id"].as_str().ok_or(BAD)?.to_owned();
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let current = source(app, self, "config", &json!({}))?;
        let mut config: toml::Table = if current.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str(&current).map_err(|_| INVALID)?
        };
        if !apply_image_context_mcp_patch(&mut config, enabled, command, args, python_path) {
            return Ok(false);
        }
        let text = toml::to_string_pretty(&config).map_err(|_| INVALID)?;
        save(&path, &text).map_err(|_| IO)?;
        if let Some(document) = self.opened.get_mut(&id) {
            document.base = Some(text);
            document.draft = None;
            document.revision = rev.saturating_add(1);
        }
        self.editors.retain(|_, editor| editor.id != id);
        Ok(true)
    }

    /// Keep Codex's MCP entry in step with the saved image-context settings.
    ///
    /// Only an explicit `stdio` choice registers a server. Other modes remove
    /// this app's entry (including the legacy id) while preserving every user
    /// server. The settings file is read here rather than from the cached
    /// view, matching the original cross-domain reconciliation contract.
    pub(crate) fn sync_codex_image_context_mcp(
        &mut self,
        app: &App,
        rev: u64,
    ) -> Result<bool, Failure> {
        let enabled = app
            .settings
            .fresh_value("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_ENABLED")
            .as_deref()
            == Some("1");
        let fetch = app
            .settings
            .fresh_value("YOUNG_ROUTER_CODEX_IMAGE_CONTEXT_FETCH")
            .unwrap_or_else(|| "auto".into())
            .trim()
            .to_ascii_lowercase();
        let enabled_now = enabled && fetch == "stdio";
        let Some(row) = document_row(app, "codex", "config") else {
            return Ok(false);
        };
        let _ = row;
        let current = source(app, self, "config", &json!({}))?;
        let config: toml::Table = if current.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str(&current).map_err(|_| INVALID)?
        };
        let value = serde_json::to_value(&config).map_err(|_| INVALID)?;
        let canonical = mcp_server_has_command(&value, IMAGE_CONTEXT_SERVER_ID)
            && !legacy_image_context_entry_present(&value);
        let needed = if enabled_now {
            !canonical
        } else {
            image_context_mcp_registered(&value)
        };
        if !needed {
            return Ok(false);
        }
        let (command, args) = rust_image_context_command(app);
        self.write_image_context_mcp(app, enabled_now, &command, &args, "", rev)
    }

    fn codex_image_context_action(&mut self, app: &App, p: &Value, rev: u64) -> Reply {
        let action = &p["action"];
        let kind = action["type"].as_str().ok_or(BAD)?;
        let payload = &action["payload"];
        let enabled = payload["enabled"].as_bool().ok_or((
            "invalid_action",
            "The Codex image-context switch is invalid",
        ))?;
        let python_path = payload["python_path"].as_str().unwrap_or("");
        let (command, args) = match payload["python"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(python) => (
                python.to_owned(),
                vec![
                    "-m".to_owned(),
                    "young_router.proxy.image_context_mcp".to_owned(),
                ],
            ),
            None => rust_image_context_command(app),
        };
        let current = document_text(app, self, "codex", "config")?.unwrap_or_default();
        let mut config: toml::Table = if current.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str(&current).map_err(|_| INVALID)?
        };
        let changed =
            if apply_image_context_mcp_patch(&mut config, enabled, &command, &args, python_path) {
                let text = toml::to_string_pretty(&config).map_err(|_| INVALID)?;
                stage_text(app, self, "codex", "config", "toml", &text, rev)?
            } else {
                false
            };
        Ok((
            json!({
                "revision": rev + u64::from(changed),
                "domain": "codex",
                "action": kind,
                "staged": changed
            }),
            changed,
        ))
    }

    pub(crate) fn refresh_codex_managed_catalog(
        &mut self,
        app: &App,
        rev: u64,
    ) -> Result<bool, Failure> {
        let Some(row) = document_row(app, "codex", "config") else {
            return Ok(false);
        };
        let id = row["id"].as_str().ok_or(BAD)?.to_owned();
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let raw = disk(&path)?.unwrap_or_default();
        let mut table = if raw.trim().is_empty() {
            toml::Table::new()
        } else {
            match toml::from_str::<toml::Table>(&raw) {
                Ok(table) => table,
                Err(_) => return Ok(false),
            }
        };
        let paths = Self::codex_managed_catalog_paths(app);
        let managed = paths[0].clone();
        let retired = [paths[1].clone(), paths[2].clone()];
        let delivery = Self::codex_catalog_delivery(&table, app);
        if delivery == "off" {
            self.codex_catalog_observation = None;
            return Ok(false);
        }
        let pointer = Self::codex_catalog_pointer(&table);
        let mut changed = false;
        let listing = app.current().listing_versioned_codex("/models");
        if listing["models"].as_array().is_none_or(Vec::is_empty) {
            // Never write an empty catalog: Codex refuses it and drops the
            // usable file it already loaded. Only a managed pointer whose
            // target is missing/unusable is removed.
            self.codex_catalog_observation = None;
            if pointer
                .as_ref()
                .is_some_and(|value| paths.iter().any(|known| known == value))
                && !pointer
                    .as_ref()
                    .is_some_and(|value| support::catalog_is_usable(value))
            {
                table.remove("model_catalog_json");
                let next = toml::to_string_pretty(&table).map_err(|_| INVALID)?;
                save(&path, &next).map_err(|_| IO)?;
                self.update_codex_catalog_document(
                    &id, &path, &next, rev, &managed, &retired, false,
                )?;
                changed = true;
            }
            return Ok(changed);
        }
        if delivery == "url" {
            self.codex_catalog_observation = None;
            let served = Self::served_catalog_url(app);
            let (active, provider) = Self::codex_active_provider(&table);
            let current = provider
                .and_then(|row| row.get("model_catalog_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .trim_end_matches('/');
            if current != served.trim_end_matches('/') || pointer.is_some() {
                table.remove("model_catalog_json");
                if let Some(provider) = table
                    .get_mut("model_providers")
                    .and_then(toml::Value::as_table_mut)
                    .and_then(|providers| providers.get_mut(&active))
                    .and_then(toml::Value::as_table_mut)
                {
                    provider.insert("model_catalog_url".into(), served.clone().into());
                }
                let next = toml::to_string_pretty(&table).map_err(|_| INVALID)?;
                save(&path, &next).map_err(|_| IO)?;
                self.update_codex_catalog_url_document(&id, &path, &next, rev, &served)?;
                changed = true;
            }
            for candidate in &paths {
                match fs::remove_file(candidate) {
                    Ok(()) => changed = true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(IO),
                }
            }
            return Ok(changed);
        }
        if delivery == "plugin" && Self::codex_plugin_enabled(&table) {
            self.codex_catalog_observation = None;
            return Ok(false);
        }
        // A single endpoint observation can be a transient 9/10 or 10/9 worker
        // view during a reload. Only rewrite an existing managed catalog after
        // two consecutive fresh observations agree on the same ID set, order
        // and duplicates ignored. A missing or unreadable file has no
        // materialized set to protect and is rebuilt immediately.
        let live_names: Vec<String> = listing["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| model["slug"].as_str().map(str::trim))
            .filter(|slug| !slug.is_empty())
            .map(str::to_owned)
            .collect();
        let mut signature = live_names.clone();
        signature.sort();
        signature.dedup();
        if let Some(existing) = catalog_model_slugs(&managed) {
            let mut existing_set = existing;
            existing_set.sort();
            existing_set.dedup();
            if existing_set != signature {
                let count = match &self.codex_catalog_observation {
                    Some((observed, count)) if observed == &signature => Some(count + 1),
                    _ => None,
                };
                self.codex_catalog_observation = Some((signature, count.unwrap_or(1)));
                if count.unwrap_or(1) < 2 {
                    return Ok(false);
                }
            } else {
                self.codex_catalog_observation = None;
            }
        } else {
            self.codex_catalog_observation = None;
        }
        let body = serde_json::to_string_pretty(&listing).map_err(|_| INVALID)?;
        if fs::read_to_string(&managed).ok().as_deref() != Some(body.as_str()) {
            save(&managed, &body).map_err(|_| IO)?;
            changed = true;
        }
        let mut next_raw = raw.clone();
        if pointer.as_ref() != Some(&managed) {
            table.insert(
                "model_catalog_json".into(),
                managed.to_string_lossy().into_owned().into(),
            );
            next_raw = toml::to_string_pretty(&table).map_err(|_| INVALID)?;
            save(&path, &next_raw).map_err(|_| IO)?;
            changed = true;
        }
        self.update_codex_catalog_document(&id, &path, &next_raw, rev, &managed, &retired, true)?;
        // The pointer now names the current managed file (or already did), so
        // historical sidecars can no longer be loaded by Codex.
        for old in &retired {
            match fs::remove_file(old) {
                Ok(()) => changed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(IO),
            }
        }
        Ok(changed)
    }

    fn update_codex_catalog_url_document(
        &mut self,
        id: &str,
        path: &Path,
        base: &str,
        rev: u64,
        url: &str,
    ) -> Result<(), Failure> {
        let Some(document) = self.opened.get_mut(id) else {
            return Ok(());
        };
        document.base = Some(base.to_owned());
        document.path = path.to_owned();
        document.revision = rev;
        if let Some(draft) = &document.draft
            && let Ok(mut table) = toml::from_str::<toml::Table>(draft)
        {
            table.remove("model_catalog_json");
            if let Some(active) = table
                .get("model_provider")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                && let Some(provider) = table
                    .get_mut("model_providers")
                    .and_then(toml::Value::as_table_mut)
                    .and_then(|providers| providers.get_mut(&active))
                    .and_then(toml::Value::as_table_mut)
            {
                provider.insert("model_catalog_url".into(), url.to_owned().into());
            }
            document.draft = toml::to_string_pretty(&table)
                .ok()
                .filter(|text| text.trim() != base.trim());
        }
        Ok(())
    }

    fn update_codex_catalog_document(
        &mut self,
        id: &str,
        path: &Path,
        base: &str,
        rev: u64,
        managed: &Path,
        retired: &[PathBuf],
        enabled: bool,
    ) -> Result<(), Failure> {
        let Some(document) = self.opened.get_mut(id) else {
            return Ok(());
        };
        document.base = Some(base.to_owned());
        document.path = path.to_owned();
        document.revision = rev;
        if let Some(draft) = &document.draft {
            let Ok(mut table) = toml::from_str::<toml::Table>(draft) else {
                return Ok(());
            };
            let draft_pointer = table
                .get("model_catalog_json")
                .and_then(toml::Value::as_str)
                .map(PathBuf::from);
            if enabled
                && draft_pointer.as_ref().is_some_and(|value| {
                    retired.contains(value)
                        || value.file_name().and_then(|name| name.to_str())
                            == Some("model-list-plugin-catalog.json")
                })
            {
                table.insert(
                    "model_catalog_json".into(),
                    managed.to_string_lossy().into_owned().into(),
                );
                document.draft = toml::to_string_pretty(&table).ok();
            } else if !enabled
                && draft_pointer
                    .as_ref()
                    .is_some_and(|value| value == managed || retired.contains(value))
            {
                table.remove("model_catalog_json");
                document.draft = toml::to_string_pretty(&table).ok();
            }
        }
        Ok(())
    }

    pub(crate) fn stage_direct_api_key(&mut self, client: &str, target: &str, value: &str) -> bool {
        let value = value.trim();
        if value.is_empty() {
            if self
                .direct_keys
                .get(client)
                .is_some_and(|(staged, _)| staged == target)
            {
                self.direct_keys.remove(client);
            }
            false
        } else {
            self.direct_keys
                .insert(client.to_owned(), (target.to_owned(), value.to_owned()));
            true
        }
    }

    pub(crate) fn direct_api_key_staged(&self, client: &str, target: &str) -> bool {
        self.direct_keys
            .get(client)
            .is_some_and(|(staged, _)| staged == target)
    }

    pub(crate) fn direct_api_key(&self, app: &App, client: &str) -> Result<String, Failure> {
        match client {
            "codex" => {
                let config = document_text(app, self, "codex", "config")?
                    .unwrap_or_default()
                    .parse::<toml::Table>()
                    .ok()
                    .unwrap_or_default();
                let auth = document_text(app, self, "codex", "auth")?
                    .unwrap_or_default()
                    .parse::<Value>()
                    .ok()
                    .unwrap_or_else(|| json!({}));
                Ok(codex_effective_key(&config, &auth).0)
            }
            "claude" => {
                let settings = document_text(app, self, "claude", "settings")?
                    .unwrap_or_default()
                    .parse::<Value>()
                    .ok()
                    .unwrap_or_else(|| json!({}));
                let env = settings["env"].as_object();
                Ok(env
                    .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        env.and_then(|env| env.get("ANTHROPIC_API_KEY"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default()
                    .to_owned())
            }
            _ => Err(BAD),
        }
    }

    fn served_catalog_url(app: &App) -> String {
        format!(
            "{}/codex/models",
            app.proxy_endpoint.lock().unwrap().trim_end_matches("/v1")
        )
    }

    fn codex_managed_catalog_paths(app: &App) -> [PathBuf; 3] {
        let home = crate::activity::codex_home(&app.home);
        [
            home.join("model-catalog.json"),
            home.join("young-router-model-catalog.json"),
            home.join("litellm-menu-model-catalog.json"),
        ]
    }

    fn loopback_url(url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "::1")
    }

    fn served_catalog_address(catalog: &str, base_url: &str) -> bool {
        let Ok(catalog) = reqwest::Url::parse(catalog.trim()) else {
            return false;
        };
        if !matches!(catalog.scheme(), "http" | "https") || !Self::loopback_url(&catalog) {
            return false;
        }
        let path = catalog.path().trim_end_matches('/');
        if matches!(path, "/codex/models" | "/codex/catalog") {
            return true;
        }
        if path != "/v1/models" {
            return false;
        }
        let Ok(base) = reqwest::Url::parse(base_url.trim()) else {
            return false;
        };
        Self::loopback_url(&base)
            && base.scheme() == catalog.scheme()
            && base.host_str() == catalog.host_str()
            && base.port_or_known_default() == catalog.port_or_known_default()
    }

    fn codex_active_provider(config: &toml::Table) -> (String, Option<&toml::Table>) {
        let active = config
            .get("model_provider")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("openai")
            .to_owned();
        let provider = config
            .get("model_providers")
            .and_then(toml::Value::as_table)
            .and_then(|providers| providers.get(&active))
            .and_then(toml::Value::as_table);
        (active, provider)
    }

    fn codex_direct_api_model(config: &toml::Table) -> Value {
        match config.get("model") {
            Some(toml::Value::String(value)) if !value.is_empty() => Value::String(value.clone()),
            Some(toml::Value::Integer(value)) if *value != 0 => Value::from(*value),
            Some(toml::Value::Float(value)) if *value != 0.0 => json!(value),
            Some(toml::Value::Boolean(true)) => Value::Bool(true),
            _ => Value::String(String::new()),
        }
    }

    fn codex_catalog_pointer(config: &toml::Table) -> Option<PathBuf> {
        config
            .get("model_catalog_json")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    fn codex_catalog_pointer_is_managed(config: &toml::Table, app: &App) -> bool {
        Self::codex_catalog_pointer(config)
            .is_some_and(|pointer| Self::codex_managed_catalog_paths(app).contains(&pointer))
    }

    fn codex_uses_yrapi_api(config: &toml::Table, auth: &Value, app: &App) -> bool {
        let (active, provider) = Self::codex_active_provider(config);
        let reserved = ["openai", "amazon-bedrock", "ollama", "lmstudio"]
            .iter()
            .any(|id| active.eq_ignore_ascii_case(id));
        let base_url = if active == "openai" {
            config
                .get("openai_base_url")
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        } else {
            provider
                .and_then(|row| row.get("base_url"))
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        };
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        if base_url.is_empty() || base_url.trim_end_matches('/') != endpoint.trim_end_matches('/') {
            return false;
        }
        let (key, _) = codex_effective_key(config, auth);
        if key.is_empty() || local_api_key(&app.current().doc).as_deref() != Some(key.as_str()) {
            return false;
        }
        let current_catalog = if reserved {
            ""
        } else {
            provider
                .and_then(|row| row.get("model_catalog_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
        };
        let expected_catalog = if reserved || Self::codex_catalog_delivery(config, app) != "url" {
            String::new()
        } else {
            Self::served_catalog_url(app)
        };
        current_catalog.trim().trim_end_matches('/')
            == expected_catalog.trim().trim_end_matches('/')
    }

    fn codex_remember_direct_connection(
        &self,
        app: &App,
        config_text: &str,
        auth_text: &str,
    ) -> Result<(), Failure> {
        let config = if config_text.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str::<toml::Table>(config_text).map_err(|_| INVALID)?
        };
        let auth = if auth_text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(auth_text).map_err(|_| INVALID)?
        };
        if !auth.is_object() {
            return Err(INVALID);
        }
        if Self::codex_uses_yrapi_api(&config, &auth, app) {
            return Ok(());
        }
        let (active, provider) = Self::codex_active_provider(&config);
        let base_url = if active == "openai" {
            config
                .get("openai_base_url")
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        } else {
            provider
                .and_then(|row| row.get("base_url"))
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        };
        let auth_mode = if active == "openai" {
            "openai_auth"
        } else {
            codex_provider_auth_mode(&active, provider)
        };
        let key = match auth_mode {
            "bearer" => provider
                .and_then(|row| row.get("experimental_bearer_token"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default(),
            "openai_auth" | "command" => auth["OPENAI_API_KEY"].as_str().unwrap_or_default(),
            _ => "",
        };
        let mut connection = json!({
            "provider": active,
            "base_url": base_url.trim_end_matches('/'),
            "model": config
                .get("model")
                .and_then(toml::Value::as_str)
                .unwrap_or_default(),
            "model_catalog_url": provider
                .and_then(|row| row.get("model_catalog_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .trim_end_matches('/'),
            "auth_mode": auth_mode,
        });
        if !key.is_empty() {
            connection["api_key"] = key.into();
        }
        if auth_mode == "env_key"
            && let Some(env_key) = provider
                .and_then(|row| row.get("env_key"))
                .and_then(toml::Value::as_str)
                .filter(|value| !value.is_empty())
        {
            connection["env_key"] = env_key.into();
        }
        if let Some(supports) = provider
            .and_then(|row| row.get("supports_standalone_web_search"))
            .and_then(toml::Value::as_bool)
        {
            connection["supports_standalone_web_search"] = supports.into();
        }
        if let Some(web_search) = config
            .get("web_search")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            connection["web_search"] = web_search.into();
        }
        store_codex_direct_connection(app, Some(&connection))
    }

    fn codex_direct_form(payload: &Value, key: &str, clear_key: bool) -> Value {
        let mut connection = json!({
            "provider": CODEX_DIRECT_PROVIDER_ID,
            "base_url": payload["base_url"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/'),
            "model": payload["model"].as_str().unwrap_or_default().trim(),
            "model_catalog_url": payload["model_catalog_url"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/'),
            "auth_mode": "bearer",
        });
        if !key.is_empty() && !clear_key {
            connection["api_key"] = key.into();
            connection["typed_key"] = true.into();
        }
        if clear_key {
            connection["clear_key"] = true.into();
        }
        connection
    }

    fn codex_apply_direct_connection(
        app: &App,
        config_text: &str,
        auth_text: &str,
        connection: &Value,
    ) -> Result<(String, String, toml::Table, Value), Failure> {
        let current_config = if config_text.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str::<toml::Table>(config_text).map_err(|_| INVALID)?
        };
        let mut auth = if auth_text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(auth_text).map_err(|_| INVALID)?
        };
        let auth = auth.as_object_mut().ok_or(INVALID)?;
        let provider_id = connection
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(CODEX_DIRECT_PROVIDER_ID);
        let base_url = connection
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/');
        let model = connection
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let mut auth_mode = connection
            .get("auth_mode")
            .and_then(Value::as_str)
            .unwrap_or("bearer")
            .trim();
        let mut key = connection
            .get("api_key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let clear_key = connection
            .get("clear_key")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let managed_catalog = Self::codex_catalog_pointer_is_managed(&current_config, app);

        if provider_id == "openai" {
            let mut result = config_text.to_owned();
            if model.is_empty() {
                result = crate::codex_toml::remove_top_level_value(&result, "model");
            } else {
                result = codex_text_patch_optional_string(
                    &result,
                    None,
                    "model",
                    &Value::String(model.to_owned()),
                )?;
            }
            result = codex_text_patch_optional_string(
                &result,
                None,
                "model_provider",
                &Value::String("openai".into()),
            )?;
            if base_url.is_empty() {
                result = crate::codex_toml::remove_top_level_value(&result, "openai_base_url");
            } else {
                result = codex_text_patch_optional_string(
                    &result,
                    None,
                    "openai_base_url",
                    &Value::String(base_url.to_owned()),
                )?;
            }
            if let Some(web_search) = connection
                .get("web_search")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                result = codex_text_patch_optional_string(
                    &result,
                    None,
                    "web_search",
                    &Value::String(web_search.to_owned()),
                )?;
            } else {
                result = crate::codex_toml::remove_top_level_value(&result, "web_search");
            }
            if managed_catalog {
                result = crate::codex_toml::remove_top_level_value(&result, "model_catalog_json");
            }
            if key.is_empty() {
                auth.remove("OPENAI_API_KEY");
            } else {
                auth.insert("OPENAI_API_KEY".into(), key.into());
            }
            let config = toml::from_str::<toml::Table>(&result).map_err(|_| INVALID)?;
            return Ok((
                result,
                serde_json::to_string_pretty(&auth).map_err(|_| INVALID)?,
                config,
                Value::Object(auth.clone()),
            ));
        }

        if !key.is_empty()
            && !clear_key
            && connection.get("typed_key").and_then(Value::as_bool) == Some(true)
        {
            auth_mode = "bearer";
        }
        let current_provider = current_config
            .get("model_providers")
            .and_then(toml::Value::as_table)
            .and_then(|providers| providers.get(provider_id));
        let old_url = current_provider
            .and_then(|provider| provider.get("base_url"))
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .trim_end_matches('/');
        if key.is_empty() && !clear_key && old_url == base_url && auth_mode == "bearer" {
            key = current_provider
                .and_then(|provider| provider.get("experimental_bearer_token"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
        let path = ["model_providers", provider_id];
        let mut result = config_text.to_owned();
        let name = current_provider
            .and_then(|provider| provider.get("name"))
            .and_then(toml::Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or("Direct API");
        result = codex_text_set_table(
            &result,
            &path,
            "name",
            &toml::Value::String(name.to_owned()),
        )?;
        result = codex_text_patch_optional_string(
            &result,
            Some(&path),
            "base_url",
            &Value::String(base_url.to_owned()),
        )?;
        result = codex_text_patch_optional_string(
            &result,
            Some(&path),
            "wire_api",
            &Value::String("responses".into()),
        )?;
        if let Some(catalog) = connection
            .get("model_catalog_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            result = codex_text_patch_optional_string(
                &result,
                Some(&path),
                "model_catalog_url",
                &Value::String(catalog.to_owned()),
            )?;
        } else {
            result = crate::codex_toml::remove_table_value(&result, &path, "model_catalog_url");
        }
        for field in [
            "experimental_bearer_token",
            "requires_openai_auth",
            "env_key",
        ] {
            result = crate::codex_toml::remove_table_value(&result, &path, field);
        }
        match auth_mode {
            "bearer" if !key.is_empty() => {
                result = codex_text_set_table(
                    &result,
                    &path,
                    "experimental_bearer_token",
                    &toml::Value::String(key.clone()),
                )?;
            }
            "openai_auth" => {
                result = codex_text_set_table(
                    &result,
                    &path,
                    "requires_openai_auth",
                    &toml::Value::Boolean(true),
                )?;
            }
            "env_key" => {
                if let Some(env_key) = connection
                    .get("env_key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    result = codex_text_set_table(
                        &result,
                        &path,
                        "env_key",
                        &toml::Value::String(env_key.to_owned()),
                    )?;
                }
            }
            _ => {}
        }
        if let Some(supports) = connection
            .get("supports_standalone_web_search")
            .and_then(Value::as_bool)
        {
            result = codex_text_set_table(
                &result,
                &path,
                "supports_standalone_web_search",
                &toml::Value::Boolean(supports),
            )?;
        } else {
            result = crate::codex_toml::remove_table_value(
                &result,
                &path,
                "supports_standalone_web_search",
            );
        }
        result = codex_text_patch_optional_string(
            &result,
            None,
            "model_provider",
            &Value::String(provider_id.to_owned()),
        )?;
        if model.is_empty() {
            result = crate::codex_toml::remove_top_level_value(&result, "model");
        } else {
            result = codex_text_patch_optional_string(
                &result,
                None,
                "model",
                &Value::String(model.to_owned()),
            )?;
        }
        if let Some(web_search) = connection
            .get("web_search")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            result = codex_text_patch_optional_string(
                &result,
                None,
                "web_search",
                &Value::String(web_search.to_owned()),
            )?;
        } else {
            result = crate::codex_toml::remove_top_level_value(&result, "web_search");
        }
        if managed_catalog {
            result = crate::codex_toml::remove_top_level_value(&result, "model_catalog_json");
        }
        if auth_mode == "openai_auth" && !key.is_empty() {
            auth.insert("OPENAI_API_KEY".into(), key.into());
        } else {
            auth.remove("OPENAI_API_KEY");
        }
        let config = toml::from_str::<toml::Table>(&result).map_err(|_| INVALID)?;
        Ok((
            result,
            serde_json::to_string_pretty(&auth).map_err(|_| INVALID)?,
            config,
            Value::Object(auth.clone()),
        ))
    }

    fn codex_local_catalog(
        app: &App,
        config: &toml::Table,
        text: &str,
        path: &[&str],
    ) -> Result<String, Failure> {
        // Codex gives static files precedence over provider URLs. Preserve
        // third-party files, but retire our own pointer when adopting the API.
        if Self::codex_catalog_pointer(config).is_some()
            && !Self::codex_catalog_pointer_is_managed(config, app)
        {
            return Ok(crate::codex_toml::remove_table_value(
                text,
                path,
                "model_catalog_url",
            ));
        }
        if !app.current().has_codex_models() {
            return Ok(text.to_owned());
        }
        let text = crate::codex_toml::remove_top_level_value(text, "model_catalog_json");
        codex_text_set_table(
            &text,
            path,
            "model_catalog_url",
            &toml::Value::String(Self::served_catalog_url(app)),
        )
    }

    fn codex_adopt_local_api(
        &self,
        app: &App,
        config_text: &str,
        auth_text: &str,
        model: Option<&str>,
    ) -> Result<(String, String, toml::Table, Value), Failure> {
        self.codex_remember_direct_connection(app, config_text, auth_text)?;
        let config = if config_text.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str::<toml::Table>(config_text).map_err(|_| INVALID)?
        };
        let mut auth = if auth_text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(auth_text).map_err(|_| INVALID)?
        };
        let auth = auth.as_object_mut().ok_or(INVALID)?;
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        let key = local_api_key(&app.current().doc).ok_or(LOCAL_KEY_UNAVAILABLE)?;
        let surface_patch = codex_surface_sync_patch(app, &config)?;
        let mut result = codex_text_remove_legacy_computer_mcp(config_text)?;
        let selected = config
            .get("model_provider")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let reserved = ["openai", "amazon-bedrock", "ollama", "lmstudio"]
            .iter()
            .any(|id| selected.eq_ignore_ascii_case(id));
        let providers = config
            .get("model_providers")
            .and_then(toml::Value::as_table);
        let names_local = |base: &str| {
            !base.trim().is_empty()
                && base.trim().trim_end_matches('/') == endpoint.trim_end_matches('/')
        };
        let provider_id = if selected == CODEX_DIRECT_PROVIDER_ID {
            CODEX_LOCAL_PROVIDER_ID.to_owned()
        } else if selected.is_empty() || reserved {
            providers
                .and_then(|providers| {
                    providers.iter().find_map(|(id, row)| {
                        let row = row.as_table()?;
                        let base = row
                            .get("base_url")
                            .and_then(toml::Value::as_str)
                            .unwrap_or_default();
                        let catalog = row
                            .get("model_catalog_url")
                            .and_then(toml::Value::as_str)
                            .unwrap_or_default();
                        (id != CODEX_DIRECT_PROVIDER_ID
                            && names_local(base)
                            && (id == CODEX_LOCAL_PROVIDER_ID
                                || Self::served_catalog_address(catalog, base)))
                        .then(|| id.clone())
                    })
                })
                .unwrap_or_else(|| CODEX_LOCAL_PROVIDER_ID.to_owned())
        } else {
            selected.to_owned()
        };
        let already_decided = providers
            .and_then(|providers| providers.get(&provider_id))
            .and_then(toml::Value::as_table)
            .and_then(|row| row.get("supports_standalone_web_search"))
            == Some(&toml::Value::Boolean(false));
        let path = ["model_providers", provider_id.as_str()];
        if !crate::codex_toml::has_table_section(&result, &path) {
            result = codex_text_set_table(
                &result,
                &path,
                "name",
                &toml::Value::String(provider_id.clone()),
            )?;
        }
        result = codex_text_patch_optional_string(
            &result,
            Some(&path),
            "base_url",
            &Value::String(endpoint.clone()),
        )?;
        result = Self::codex_local_catalog(app, &config, &result, &path)?;
        result = codex_text_patch_optional_string(
            &result,
            Some(&path),
            "wire_api",
            &Value::String("responses".into()),
        )?;
        result = codex_text_remove_provider_auth(&result, &path);
        result = crate::codex_toml::remove_table_value(&result, &path, "env_key");
        result = crate::codex_toml::remove_table_value(&result, &path, "experimental_bearer_token");
        result = codex_text_set_table(
            &result,
            &path,
            "requires_openai_auth",
            &toml::Value::Boolean(true),
        )?;
        if !already_decided {
            result = codex_text_set_table(
                &result,
                &path,
                "supports_standalone_web_search",
                &toml::Value::Boolean(true),
            )?;
            result = crate::codex_toml::set_top_level_value(
                &result,
                "web_search",
                &toml::Value::String("live".into()),
            )
            .map_err(codex_edit_failure)?;
        }
        result = codex_text_patch_optional_string(
            &result,
            None,
            "model_provider",
            &Value::String(provider_id),
        )?;
        if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
            result = codex_text_patch_optional_string(
                &result,
                None,
                "model",
                &Value::String(model.to_owned()),
            )?;
        }
        // Apply only discovered plugin state changes so unrelated plugin
        // tables and their unknown fields remain byte-for-byte untouched.
        if let Some(plugins) = surface_patch {
            result = codex_text_apply_enabled_entries_patch(&result, "plugins", &plugins)?;
        }
        auth.insert("OPENAI_API_KEY".into(), key.into());
        let parsed = toml::from_str::<toml::Table>(&result).map_err(|_| INVALID)?;
        Ok((
            result,
            serde_json::to_string_pretty(&auth).map_err(|_| INVALID)?,
            parsed,
            Value::Object(auth.clone()),
        ))
    }

    fn codex_catalog_delivery(config: &toml::Table, app: &App) -> &'static str {
        const RESERVED: [&str; 4] = ["openai", "amazon-bedrock", "ollama", "lmstudio"];
        let (active, provider) = Self::codex_active_provider(config);
        let reserved = RESERVED.iter().any(|id| active.eq_ignore_ascii_case(id));
        let base_url = if reserved {
            config
                .get("openai_base_url")
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
        } else {
            provider
                .and_then(|row| row.get("base_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
        };
        let catalog_url = if reserved {
            ""
        } else {
            provider
                .and_then(|row| row.get("model_catalog_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
        };
        if Self::served_catalog_address(catalog_url, base_url) {
            return "url";
        }
        let Some(pointer) = Self::codex_catalog_pointer(config) else {
            return "off";
        };
        let managed = Self::codex_managed_catalog_paths(app);
        if managed.iter().any(|path| path == &pointer) {
            return "file";
        }
        if pointer.file_name().and_then(|name| name.to_str())
            == Some("model-list-plugin-catalog.json")
        {
            return "plugin";
        }
        "off"
    }

    fn codex_plugin_enabled(config: &toml::Table) -> bool {
        config
            .get("plugins")
            .and_then(toml::Value::as_table)
            .and_then(|plugins| {
                plugins.iter().find_map(|(name, row)| {
                    name.contains("model-list-plugin").then(|| {
                        row.as_table()
                            .and_then(|row| row.get("enabled"))
                            .and_then(toml::Value::as_bool)
                            == Some(true)
                    })
                })
            })
            .unwrap_or(false)
    }

    fn codex_uses_local_provider(table: &toml::Table, app: &App) -> bool {
        let active = table
            .get("model_provider")
            .and_then(toml::Value::as_str)
            .unwrap_or("openai");
        let endpoint = table
            .get("model_providers")
            .and_then(toml::Value::as_table)
            .and_then(|providers| providers.get(active))
            .and_then(toml::Value::as_table)
            .and_then(|row| row.get("base_url"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .trim_end_matches("/");
        let own_endpoint = app.proxy_endpoint.lock().unwrap().clone();
        endpoint == own_endpoint.trim().trim_end_matches("/")
    }

    pub(crate) fn codex_model_catalog_enabled(&self, app: &App) -> bool {
        let row = files(&app.home)
            .into_iter()
            .find(|row| row["domain"] == "codex" && row["document"] == "config");
        let Some(row) = row else {
            return false;
        };
        let Some(path) = row["path"].as_str().map(PathBuf::from) else {
            return false;
        };
        let id = row["id"].as_str().unwrap_or_default();
        let raw = self
            .opened
            .get(id)
            .and_then(|doc| doc.base.clone())
            .or_else(|| disk(&path).ok().flatten())
            .unwrap_or_default();
        let Ok(config) = toml::from_str::<toml::Table>(&raw) else {
            return false;
        };
        Self::codex_catalog_delivery(&config, app) != "off"
    }

    fn codex_editor_state(&self, app: &App) -> (toml::Table, Value, Vec<String>) {
        let mut errors = Vec::new();
        // Diagnostics must never include the parser's source excerpt or credentials.
        let config = match document_text(app, self, "codex", "config") {
            Ok(Some(raw)) => toml::from_str::<toml::Table>(&raw).unwrap_or_else(|error| {
                let mut message = "config.toml is not valid TOML".to_owned();
                if let Some(span) = error.span()
                    && span.start < raw.len()
                    && let Some(prefix) = raw.get(..span.start)
                {
                    let line = prefix.matches('\n').count() + 1;
                    let column = prefix
                        .rsplit('\n')
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .count()
                        + 1;
                    message.push_str(&format!(" (line {line}, column {column})"));
                }
                errors.push(message);
                toml::Table::new()
            }),
            Ok(None) => toml::Table::new(),
            Err(_) => {
                errors.push("Could not read Codex config file".into());
                toml::Table::new()
            }
        };
        let auth = match document_text(app, self, "codex", "auth") {
            Ok(None) => json!({}),
            Ok(Some(raw))
                if raw.is_empty()
                    && document_row(app, "codex", "auth")
                        .is_some_and(|row| row["exists"] == false) =>
            {
                json!({})
            }
            Ok(Some(raw)) => match serde_json::from_str::<Value>(&raw) {
                Ok(value) if value.is_object() => value,
                Ok(_) => {
                    errors.push("auth.json must be a JSON object".into());
                    json!({})
                }
                Err(error) => {
                    let line = error.line();
                    let column = if error.is_eof() {
                        raw.rsplit('\n').next().unwrap_or_default().chars().count() + 1
                    } else {
                        raw.split('\n')
                            .nth(line.saturating_sub(1))
                            .unwrap_or_default()
                            .get(..error.column().saturating_sub(1))
                            .map_or(error.column(), |prefix| prefix.chars().count() + 1)
                    };
                    errors.push(format!(
                        "auth.json is not valid JSON (line {line}, column {column})"
                    ));
                    json!({})
                }
            },
            Err(_) => {
                errors.push("Could not read Codex auth file".into());
                json!({})
            }
        };
        if errors.is_empty() {
            errors = support::codex_config_errors(&config);
        }
        (config, auth, errors)
    }

    fn validate_codex(&mut self, app: &App) -> bool {
        let (_, _, errors) = self.codex_editor_state(app);
        self.codex_validation_issues = errors
            .into_iter()
            .map(|message| {
                json!({
                    "path":"", "code":"invalid", "message":message, "severity":"error"
                })
            })
            .collect();
        self.codex_validation_issues.is_empty()
    }

    fn codex_client_state(&self, app: &App, rev: u64) -> Value {
        let (config, auth, errors) = self.codex_editor_state(app);
        let (active, provider) = Self::codex_active_provider(&config);
        let reserved = ["openai", "amazon-bedrock", "ollama", "lmstudio"]
            .iter()
            .any(|id| active.eq_ignore_ascii_case(id));
        let visible_provider = if reserved { None } else { provider };
        let base_url = if active == "openai" {
            config
                .get("openai_base_url")
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
        } else {
            visible_provider
                .and_then(|row| row.get("base_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
        };
        let catalog = if active == "openai" {
            String::new()
        } else {
            visible_provider
                .and_then(|row| row.get("model_catalog_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let (key, key_carrier) = codex_effective_key(&config, &auth);
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        let local = !base_url.is_empty()
            && base_url.trim().trim_end_matches('/') == endpoint.trim_end_matches('/');
        let yrapi = Self::codex_uses_yrapi_api(&config, &auth, app);
        let config_exists =
            document_row(app, "codex", "config").is_some_and(|row| row["exists"] == true);
        let auth_file_exists =
            document_row(app, "codex", "auth").is_some_and(|row| row["exists"] == true);
        let model_catalog = Self::codex_catalog_delivery(&config, app);
        let standalone_search = codex_standalone_search_enabled(&config);
        let image_context_mcp = serde_json::to_value(&config)
            .ok()
            .is_some_and(|value| image_context_mcp_registered(&value));
        let feature_rows = codex_snapshot_features_with_installed(&config, &app.home);
        let runtime = app.current();
        let mut warnings = Vec::new();
        let models = if local_api_key(&runtime.doc).is_some() {
            support::codex_models(&runtime.doc)
        } else {
            warnings.push("LiteLLM master key is unavailable or malformed: the proxy would refuse a client that presented a placeholder key.");
            Vec::new()
        };
        json!({
            "domain": "codex",
            "revision": rev.max(1),
            "config_exists": config_exists,
            "auth_file_exists": auth_file_exists,
            "uses_local_api": local,
            "uses_yrapi_api": yrapi,
            "standalone_search": standalone_search,
            "image_context_mcp": image_context_mcp,
            "structured": codex_structured_snapshot(&config, feature_rows, &auth),
            "direct_api": {
                "base_url": support::public_direct_api_url(&json!(base_url)),
                "model": Self::codex_direct_api_model(&config),
                "model_catalog_url": support::public_direct_api_url(&json!(catalog)),
                "auth_mode": "bearer",
                "key_configured": !key.is_empty(),
                "key_fingerprint": support::key_fingerprint(key_carrier, &key)
            },
            "clients": {
                "codex": {
                    "uses_local_api": local,
                    "uses_yrapi_api": yrapi,
                    "model_list_enabled": model_catalog != "off"
                }
            },
            "validation_errors": errors,
            "warnings": warnings,
            "models": models,
            "raw_editor_available": true,
            "model_catalog": {
                "enabled": model_catalog != "off",
                "public_models": if model_catalog == "off" {
                    Vec::new()
                } else {
                    let listing = runtime.listing_base("/models", true);
                    support::public_catalog_models(&models, &listing)
                },
                "delivery": model_catalog
            }
        })
    }

    fn claude_client_state(&self, app: &App, rev: u64) -> Value {
        let settings = document_text(app, self, "claude", "settings")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or_else(|| json!({}));
        let risk_confirmations = claude_risk_codes(&settings);
        let env = settings.get("env").and_then(Value::as_object);
        let base_url = env
            .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default();
        let bearer = env
            .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty());
        let api_key = env
            .and_then(|env| env.get("ANTHROPIC_API_KEY"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty());
        let auth_mode = if bearer.is_none() && api_key.is_some() {
            "x-api-key"
        } else {
            "bearer"
        };
        let key = bearer.or(api_key);
        let desktop_raw = document_text(app, self, "clients", "claude_desktop_config")
            .ok()
            .flatten();
        let desktop_value = desktop_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let desktop_url = desktop_value["inferenceGatewayBaseUrl"]
            .as_str()
            .map(|value| value.trim_end_matches('/').to_owned())
            .unwrap_or_default();
        let desktop_key = desktop_value["inferenceGatewayApiKey"]
            .as_str()
            .filter(|value| !value.trim().is_empty());
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        let is_local = |url: &str| local_claude_endpoint(url, &endpoint);
        let local_key = local_api_key(&app.current().doc);
        let code_local = is_local(&base_url);
        let desktop_local = is_local(&desktop_url);
        let code_yrapi =
            code_local && key.is_some_and(|value| local_key.as_deref() == Some(value.trim()));
        let desktop_yrapi = desktop_local
            && desktop_key.is_some_and(|value| {
                let value = value.trim();
                local_key.as_deref() == Some(value) || value.starts_with("__sealed__:")
            });
        let (nonstream_fallback, auto_mode, auto_memory) = claude_surface_snapshot(&settings);
        let settings_file_exists =
            document_row(app, "claude", "settings").is_some_and(|row| row["exists"] == true);
        let settings_snapshot = support::claude_settings_snapshot(
            &settings,
            settings_file_exists,
            rev.max(1),
            risk_confirmations,
        );
        let desktop_row_exists = document_row(app, "clients", "claude_desktop_config").is_some();
        let desktop_exists = document_row(app, "clients", "claude_desktop_config")
            .is_some_and(|row| row["exists"] == true);
        let desktop_snapshot = if desktop_row_exists {
            support::claude_desktop_snapshot(Some(&desktop_value), desktop_exists)
        } else {
            json!({"available":false})
        };
        let developer_raw = document_text(app, self, "clients", "claude_desktop_developer")
            .ok()
            .flatten();
        let developer_row_exists =
            document_row(app, "clients", "claude_desktop_developer").is_some();
        let developer_exists = document_row(app, "clients", "claude_desktop_developer")
            .is_some_and(|row| row["exists"] == true);
        let developer_value = developer_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let developer_snapshot = if developer_row_exists {
            support::claude_developer_snapshot(Some(&developer_value), developer_exists)
        } else {
            json!({"available":false})
        };
        json!({
            "domain": "claude",
            "revision": rev.max(1),
            "settings": settings_snapshot,
            "direct_api": {
                "base_url": support::public_direct_api_url(&json!(base_url)),
                "model": settings_snapshot.get("model").and_then(Value::as_str).unwrap_or(""),
                "auth_mode": auth_mode,
                "key_configured": key.is_some(),
                "key_fingerprint": support::key_fingerprint(auth_mode, key.unwrap_or(""))
            },
            "desktop": desktop_snapshot,
            "developer": developer_snapshot,
            "clients": {
                "claudeCode": {
                    "uses_local_api": code_local,
                    "uses_yrapi_api": code_yrapi,
                    "model_list_enabled": settings.pointer("/modelPicker/replaceBuiltInOptions") == Some(&Value::Bool(true)),
                    "nonstream_fallback_enabled": nonstream_fallback,
                    "auto_mode_enabled": auto_mode,
                    "auto_memory_enabled": auto_memory
                },
                "claudeDesktop": {
                    "uses_local_api": desktop_local,
                    "uses_yrapi_api": desktop_yrapi,
                    "model_list_enabled": desktop_model_list_enabled(app, &desktop_value)
                }
            }
        })
    }

    pub(crate) fn claude_risk_confirmations(&self, app: &App) -> Vec<String> {
        let settings = document_text(app, self, "claude", "settings")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or_else(|| json!({}));
        claude_risk_codes(&settings)
    }

    /// Reconcile Claude Code's generated model picker from the same live public
    /// list the gateway serves. Only settings that already opt into replacing
    /// Claude's built-in models are owned by this generator.
    pub(crate) fn refresh_claude_model_picker(
        &mut self,
        app: &App,
        rev: u64,
    ) -> Result<bool, Failure> {
        if self.dirty("claude") {
            return Ok(false);
        }
        let mut changed = self.maintain_claude_desktop_profile(app)?;
        let Some(row) = files(&app.home)
            .into_iter()
            .find(|row| row["domain"] == "claude" && row["document"] == "settings")
        else {
            return Ok(changed);
        };
        let id = row["id"].as_str().ok_or(BAD)?;
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let raw = disk(&path)?.unwrap_or_default();
        let Ok(current) = serde_json::from_str::<Value>(&raw) else {
            return Ok(changed);
        };
        if !current.is_object() {
            return Ok(changed);
        }
        let effective = self.claude_effective_settings(app, &current);
        if current.pointer("/modelPicker/replaceBuiltInOptions") != Some(&Value::Bool(true))
            || self.claude_model_list_plugin_owns(app, &effective)
        {
            return Ok(changed);
        }
        if let Some(document) = self.opened.get(id) {
            if document.draft.is_some() || document.base.as_deref() != Some(raw.as_str()) {
                return Ok(changed);
            }
        }

        let Some(models) = claude_code_listing_models(app) else {
            return Ok(changed);
        };
        if models.is_empty() {
            return Ok(changed);
        }
        let next = claude_code_picker_with_models(app, &current, &models);
        if &next == &current {
            return Ok(changed);
        }
        let body = serde_json::to_string_pretty(&next).map_err(|_| INVALID)? + "\n";
        if disk(&path)?.as_deref() != Some(raw.as_str()) {
            return Ok(false);
        }
        save(&path, &body).map_err(|_| IO)?;
        self.set_claude_settings_baseline(Some(next.clone()), body.as_bytes().to_vec());
        if let Some(document) = self.opened.get_mut(id) {
            document.base = Some(body);
            document.draft = None;
            document.revision = rev + 1;
        }
        changed = true;
        Ok(changed)
    }

    fn maintain_claude_desktop_profile(&mut self, app: &App) -> Result<bool, Failure> {
        if self.claude_desktop_pending.is_some() || claude_desktop_paths(app).1.is_none() {
            return Ok(false);
        }
        let Some(row) = document_row(app, "claude", "desktop") else {
            return Ok(false);
        };
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let raw = disk(&path)?.unwrap_or_default();
        let Ok(mut config) = serde_json::from_str::<Value>(&raw) else {
            return Ok(false);
        };
        if !config.is_object() {
            return Ok(false);
        }
        if self
            .opened
            .get("claude.desktop")
            .is_some_and(|document| document.draft.is_some())
        {
            return Ok(false);
        }
        let mut changed = false;
        if config
            .get("inferenceModels")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
            && let Some(root) = config.as_object_mut()
        {
            root.remove("inferenceModels");
            changed = true;
        }
        let names = config
            .get("inferenceModels")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        row.as_str()
                            .or_else(|| row.get("name").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let recorded = read_generated_claude_models(app, "claudeDesktop");
        let generated = recorded.iter().any(|name| names.contains(name));
        let derived = names.iter().any(|name| derived_desktop_alias(name));
        if !names.is_empty() && (generated || derived) {
            if let Some(root) = config.as_object_mut() {
                root.remove("inferenceModels");
            }
            write_generated_claude_models(app, "claudeDesktop", &[])?;
            changed = true;
        } else if names.is_empty() && !recorded.is_empty() {
            write_generated_claude_models(app, "claudeDesktop", &[])?;
        }
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        let local_key = local_api_key(&app.current().doc);
        let desktop_local = config
            .get("inferenceGatewayBaseUrl")
            .and_then(Value::as_str)
            .is_some_and(|url| local_claude_endpoint(url, &endpoint));
        let desktop_key = config
            .get("inferenceGatewayApiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let yrapi = desktop_local
            && (local_key.as_deref() == Some(desktop_key)
                || desktop_key.starts_with("__sealed__:"));
        let has_1m = app.current().listing_base("/models", true)["data"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| {
                row["max_input_tokens"]
                    .as_u64()
                    .is_some_and(|window| window >= 1_000_000)
            });
        if yrapi
            && has_1m
            && config.get("modelPrefer1mContext").is_none()
            && let Some(root) = config.as_object_mut()
        {
            root.insert("modelPrefer1mContext".into(), true.into());
            changed = true;
        }
        if !changed {
            return Ok(false);
        }
        let body = serde_json::to_string_pretty(&config).map_err(|_| INVALID)? + "\n";
        save(&path, &body).map_err(|_| IO)?;
        self.claude_desktop_baseline = Some(body.as_bytes().to_vec());
        if let Some(document) = self.opened.get_mut("claude.desktop") {
            document.base = Some(body);
            document.draft = None;
        }
        Ok(true)
    }

    /// Keep a managed Antigravity gateway's selected model in the live
    /// catalog after routes change. The Python desktop runtime does this in
    /// its client-model refresh path. User-owned Antigravity configurations
    /// and open edits are left untouched.
    pub(crate) fn refresh_antigravity_gateway_default(
        &mut self,
        app: &App,
        rev: u64,
    ) -> Result<bool, Failure> {
        let Some(row) = document_row(app, "antigravity", "config") else {
            return Ok(false);
        };
        let id = row["id"].as_str().ok_or(BAD)?;
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let Some(raw) = disk(&path)? else {
            return Ok(false);
        };
        if let Some(document) = self.opened.get(id)
            && (document.draft.is_some() || document.base.as_deref() != Some(raw.as_str()))
        {
            return Ok(false);
        }
        let Ok(mut current) = serde_json::from_str::<Value>(&raw) else {
            return Ok(false);
        };
        if !current.is_object() {
            return Ok(false);
        }
        let endpoint = app
            .proxy_endpoint
            .lock()
            .map_err(|_| ("persistence_error", "Unable to read the local API endpoint"))?
            .trim_end_matches("/v1")
            .trim_end_matches('/')
            .to_owned();
        let live = app.current();
        if !antigravity::managed(&current, &endpoint, &live.key) {
            return Ok(false);
        }
        let catalog = live.antigravity(&app.home);
        let Some(rows) = catalog["list"].as_array() else {
            return Ok(false);
        };
        let selected = current["models"]["defaultModelId"]
            .as_str()
            .unwrap_or_default();
        let default = antigravity::preferred_model(&live, rows, selected);
        if selected == default {
            return Ok(false);
        }
        if default.is_empty() {
            current["models"]
                .as_object_mut()
                .ok_or(INVALID)?
                .remove("defaultModelId");
        } else {
            current["models"]["defaultModelId"] = default.into();
        }
        let next = serde_json::to_string_pretty(&current).map_err(|_| INVALID)? + "\n";
        save(&path, &next).map_err(|_| IO)?;
        if let Some(document) = self.opened.get_mut(id) {
            document.base = Some(next);
            document.draft = None;
            document.revision = rev.saturating_add(1);
        }
        Ok(true)
    }

    fn claude_model_list_plugin_owns(&self, app: &App, settings: &Value) -> bool {
        let mut enabled_in_host = claude_names_plugin(&settings["enabledPlugins"]);
        if !enabled_in_host
            && let Some(path) = document_path(app, "claude", "settings")
            && let Ok(Some(bytes)) = strict_regular_bytes(&path)
            && let Some(disk) = claude_document_value(Some(&bytes))
        {
            enabled_in_host = claude_names_plugin(&disk["enabledPlugins"]);
        }
        if !enabled_in_host {
            return false;
        }
        let local_api = settings
            .pointer("/env/ANTHROPIC_BASE_URL")
            .and_then(Value::as_str)
            .is_some_and(|url| {
                let endpoint = app.proxy_endpoint.lock().unwrap().clone();
                local_claude_endpoint(url, &endpoint)
            });
        let key = settings["env"]["ANTHROPIC_AUTH_TOKEN"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                settings["env"]["ANTHROPIC_API_KEY"]
                    .as_str()
                    .filter(|value| !value.is_empty())
            })
            .map(str::trim)
            .unwrap_or_default();
        if local_api && !key.is_empty() && local_api_key(&app.current().doc).as_deref() == Some(key)
        {
            return true;
        }
        claude_plugin_target_enabled(app)
    }

    fn use_direct_api(&mut self, app: &App, client: &str, payload: &Value, rev: u64) -> Reply {
        let action = payload.as_object().ok_or(DIRECT_ACTION_INVALID)?;
        let options = if client == "codex" {
            "model_catalog_url"
        } else if client == "claude" {
            "auth_mode"
        } else {
            return Err(BAD);
        };
        let allowed = ["base_url", "model", "key_token", options, "clear_key"];
        if action.keys().any(|key| !allowed.contains(&key.as_str())) {
            return Err(DIRECT_ACTION_INVALID);
        }
        if action.iter().any(|(key, value)| {
            key != "clear_key" && allowed.contains(&key.as_str()) && !value.is_string()
        }) {
            return Err(DIRECT_ACTION_INVALID);
        }
        let clear_key = match payload.get("clear_key") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(DIRECT_ACTION_INVALID),
        };
        let base_url = direct_url(
            payload["base_url"].as_str().unwrap_or(""),
            true,
            "invalid_direct_api_url",
        )?;
        let catalog_url = if client == "codex" {
            direct_url(
                payload["model_catalog_url"].as_str().unwrap_or(""),
                false,
                "invalid_model_catalog_url",
            )?
        } else {
            String::new()
        };
        let key_token = payload["key_token"].as_str().unwrap_or("");
        let staged_key = if key_token.is_empty() {
            None
        } else {
            let Some((target, value)) = self.direct_keys.get(client) else {
                return Err(DIRECT_KEY_INVALID);
            };
            if target != key_token {
                return Err(DIRECT_KEY_INVALID);
            }
            Some(value.clone())
        };
        let requested_key = if clear_key { None } else { staged_key };
        if client == "codex" {
            let config_text = document_text(app, self, "codex", "config")?.unwrap_or_default();
            let auth_text = document_text(app, self, "codex", "auth")?.unwrap_or_default();
            let config: toml::Table = if config_text.trim().is_empty() {
                toml::Table::new()
            } else {
                toml::from_str(&config_text).map_err(|_| INVALID)?
            };
            let auth: Value = if auth_text.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&auth_text).map_err(|_| INVALID)?
            };
            if !auth.is_object() {
                return Err(INVALID);
            }
            let key = requested_key.as_deref().unwrap_or_default();
            let mut form = Self::codex_direct_form(payload, key, clear_key);
            form["base_url"] = base_url.clone().into();
            form["model_catalog_url"] = catalog_url.clone().into();
            let (active, _) = Self::codex_active_provider(&config);
            let reserved = ["openai", "amazon-bedrock", "ollama", "lmstudio"]
                .iter()
                .any(|id| active.eq_ignore_ascii_case(id));
            let expected_catalog =
                if reserved || Self::codex_catalog_delivery(&config, app) != "url" {
                    String::new()
                } else {
                    Self::served_catalog_url(app)
                };
            let endpoint = app.proxy_endpoint.lock().unwrap().clone();
            let local = !base_url.is_empty()
                && base_url.trim_end_matches('/') == endpoint.trim_end_matches('/');
            let local_key = local_api_key(&app.current().doc);
            let adopt_local = local
                && !key.is_empty()
                && local_key.as_deref() == Some(key.trim())
                && catalog_url.trim_end_matches('/') == expected_catalog.trim_end_matches('/');
            let (next_config, next_auth, parsed_config, parsed_auth) = if adopt_local {
                self.codex_adopt_local_api(
                    app,
                    &config_text,
                    &auth_text,
                    payload.get("model").and_then(Value::as_str),
                )?
            } else {
                let next =
                    Self::codex_apply_direct_connection(app, &config_text, &auth_text, &form)?;
                store_codex_direct_connection(app, Some(&form))?;
                next
            };
            self.stage_codex_pair(
                app,
                &next_config,
                &next_auth,
                &parsed_config,
                &parsed_auth,
                rev,
            )?;
            self.commit(&["codex"], "apply", &json!({"revision": rev}), rev)?;
            self.direct_keys.remove(client);
            return Ok((
                json!({
                    "revision": rev + 1,
                    "action_summary": {}
                }),
                true,
            ));
        }
        if client != "claude" {
            return Err(BAD);
        }
        let base_url = claude_messages_base(&base_url);
        let auth_mode = payload["auth_mode"].as_str().unwrap_or("bearer");
        if !matches!(auth_mode, "bearer" | "x-api-key") {
            return Err(DIRECT_AUTH_INVALID);
        }
        let code_backup = app
            .runtime
            .join("client-state/claude-direct-connection.json");
        let desktop_backup = app
            .runtime
            .join("client-state/claude-desktop-direct-connection.json");
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        let local_key = local_api_key(&app.current().doc);
        let local_pair = requested_key.as_deref().is_some_and(|key| {
            local_claude_endpoint(&base_url, &endpoint) && local_key.as_deref() == Some(key.trim())
        });
        if local_pair {
            let settings = self.claude_action_settings(app, &json!({}))?;
            let model = payload.get("model").and_then(Value::as_str);
            self.adopt_claude_code_local(app, &settings, model, &code_backup, rev)?;
            let desktop = self.current_claude_desktop(app)?;
            self.adopt_claude_desktop_local(app, &desktop, &desktop_backup, rev)?;
            self.commit(
                &["claude", "clients"],
                "apply",
                &json!({"revision": rev}),
                rev,
            )?;
            self.refresh_claude_baseline(app);
            self.direct_keys.remove(client);
            return Ok((json!({"revision": rev + 1,"action_summary":{}}), true));
        }
        let settings_text =
            document_text(app, self, "claude", "settings")?.unwrap_or_else(|| "{}".into());
        let settings: Value = if settings_text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&settings_text).map_err(|_| INVALID)?
        };
        let root = settings.as_object().cloned().ok_or(INVALID)?;
        let mut env = match root.get("env") {
            Some(value) => value.as_object().cloned().ok_or(INVALID)?,
            None => serde_json::Map::new(),
        };
        let previous_base = env
            .get("ANTHROPIC_BASE_URL")
            .and_then(Value::as_str)
            .map(claude_messages_base)
            .unwrap_or_default();
        let auth_key = if auth_mode == "x-api-key" {
            "ANTHROPIC_API_KEY"
        } else {
            "ANTHROPIC_AUTH_TOKEN"
        };
        let old_key = env
            .get(auth_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned);
        let currently_yrapi = local_claude_endpoint(
            env.get("ANTHROPIC_BASE_URL")
                .and_then(Value::as_str)
                .unwrap_or(""),
            &endpoint,
        ) && env
            .get("ANTHROPIC_AUTH_TOKEN")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|key| local_key.as_deref() == Some(key));
        let selected_key = requested_key.clone().or_else(|| {
            (!clear_key && previous_base == base_url && !currently_yrapi)
                .then_some(old_key)
                .flatten()
        });
        env.insert("ANTHROPIC_BASE_URL".into(), base_url.clone().into());
        env.remove("ANTHROPIC_API_KEY");
        env.remove("ANTHROPIC_AUTH_TOKEN");
        env.remove("ANTHROPIC_MODEL");
        if let Some(key) = &selected_key {
            env.insert(auth_key.into(), key.clone().into());
        }
        let mut root = root;
        root.insert("env".into(), Value::Object(env));
        if let Some(model) = payload["model"].as_str().map(str::trim) {
            if model.is_empty() {
                root.remove("model");
            } else {
                root.insert("model".into(), model.to_owned().into());
            }
        }
        let next_settings_value = Value::Object(root);
        if !support::claude_settings_valid(&next_settings_value) {
            return Err(INVALID);
        }
        let next_settings =
            serde_json::to_string_pretty(&next_settings_value).map_err(|_| INVALID)? + "\n";
        stage_text(app, self, "claude", "settings", "json", &next_settings, rev)?;
        let desktop = self.current_claude_desktop(app)?;
        let mut next_desktop = desktop.as_object().cloned().ok_or(INVALID)?;
        next_desktop.insert("inferenceProvider".into(), "gateway".into());
        next_desktop.insert("inferenceGatewayBaseUrl".into(), base_url.clone().into());
        next_desktop.insert(
            "inferenceGatewayAuthScheme".into(),
            auth_mode.to_owned().into(),
        );
        if let Some(key) = &selected_key {
            next_desktop.insert("inferenceGatewayApiKey".into(), key.clone().into());
        } else {
            next_desktop.remove("inferenceGatewayApiKey");
        }
        next_desktop.remove("inferenceModels");
        let next_desktop = Value::Object(next_desktop);
        if !support::claude_desktop_valid(&next_desktop) {
            return Err(INVALID);
        }
        self.stage_claude_desktop_document(app, &desktop, &next_desktop, rev)?;
        let mut remembered = json!({
            "provider":"gateway",
            "base_url":base_url,
            "auth_mode":auth_mode
        });
        if let Some(model) = payload["model"]
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            remembered["model"] = model.into();
        }
        if let Some(key) = &selected_key {
            remembered["api_key"] = key.clone().into();
        }
        store_claude_connection(&code_backup, &remembered)?;
        store_claude_connection(&desktop_backup, &remembered)?;
        self.commit(
            &["claude", "clients"],
            "apply",
            &json!({"revision": rev}),
            rev,
        )?;
        self.refresh_claude_baseline(app);
        self.direct_keys.remove(client);
        Ok((
            json!({
                "revision": rev + 1,
                "action_summary": {}
            }),
            true,
        ))
    }

    fn set_codex_model_catalog(&mut self, app: &App, enabled: bool, rev: u64) -> Reply {
        let row = files(&app.home)
            .into_iter()
            .find(|row| row["domain"] == "codex" && row["document"] == "config")
            .ok_or(BAD)?;
        let id = row["id"].as_str().ok_or(BAD)?.to_owned();
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let disk_raw = disk(&path)?.unwrap_or_default();
        if self
            .opened
            .get(&id)
            .is_some_and(|doc| doc.base.as_deref() != Some(disk_raw.as_str()))
        {
            return Err(CONFLICT);
        }
        let parsed = if disk_raw.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str::<toml::Table>(&disk_raw).map_err(|_| INVALID)?
        };
        let managed_paths = Self::codex_managed_catalog_paths(app);
        let managed = managed_paths[0].clone();
        let delivery = Self::codex_catalog_delivery(&parsed, app);
        let url_enabled = delivery == "url";
        let file_enabled = delivery == "file";
        let already_enabled = delivery != "off";
        let use_url = enabled && Self::codex_uses_local_provider(&parsed, app);
        let url = Self::served_catalog_url(app);
        if enabled && !use_url && (!file_enabled || !managed.is_file()) {
            let listing = app.current().listing_versioned_codex("/models");
            if listing["models"].as_array().is_none_or(Vec::is_empty) {
                return Err((
                    "catalog_unavailable",
                    "Mothaw has no public models to publish",
                ));
            }
            let body = serde_json::to_string_pretty(&listing).map_err(|_| INVALID)?;
            save(&managed, &body).map_err(|_| IO)?;
        }
        let mut next = parsed;
        if enabled && use_url {
            next.remove("model_catalog_json");
        } else if enabled {
            next.insert(
                "model_catalog_json".into(),
                managed.to_string_lossy().into_owned().into(),
            );
        } else if already_enabled {
            next.remove("model_catalog_json");
        }
        if enabled && use_url {
            let active = next
                .get("model_provider")
                .and_then(toml::Value::as_str)
                .unwrap_or("openai")
                .to_owned();
            if let Some(provider) = next
                .get_mut("model_providers")
                .and_then(toml::Value::as_table_mut)
                .and_then(|providers| providers.get_mut(&active))
                .and_then(toml::Value::as_table_mut)
            {
                provider.insert("model_catalog_url".into(), url.clone().into());
            }
        } else if !enabled && url_enabled {
            let active = next
                .get("model_provider")
                .and_then(toml::Value::as_str)
                .unwrap_or("openai")
                .to_owned();
            if let Some(provider) = next
                .get_mut("model_providers")
                .and_then(toml::Value::as_table_mut)
                .and_then(|providers| providers.get_mut(&active))
                .and_then(toml::Value::as_table_mut)
            {
                provider.remove("model_catalog_url");
            }
        }
        let next_raw = toml::to_string_pretty(&next).map_err(|_| INVALID)?;
        let changed = disk_raw != next_raw;
        if changed {
            save(&path, &next_raw).map_err(|_| IO)?;
        }
        if (enabled && use_url) || (!enabled && already_enabled) {
            for path in &managed_paths {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(IO),
                }
            }
        }
        let next_rev = rev + u64::from(changed);
        let document = self.opened.entry(id).or_insert_with(|| Document {
            domain: "codex".into(),
            name: "config".into(),
            path: path.clone(),
            language: "toml".into(),
            base: Some(disk_raw.clone()),
            draft: None,
            revision: rev,
        });
        document.base = Some(next_raw.clone());
        if let Some(draft) = &document.draft
            && let Ok(mut table) = toml::from_str::<toml::Table>(draft)
        {
            if enabled && use_url {
                table.remove("model_catalog_json");
            } else if enabled {
                table.insert(
                    "model_catalog_json".into(),
                    managed.to_string_lossy().into_owned().into(),
                );
            } else if already_enabled {
                table.remove("model_catalog_json");
            }
            if enabled && use_url {
                let active = table
                    .get("model_provider")
                    .and_then(toml::Value::as_str)
                    .unwrap_or("openai")
                    .to_owned();
                if let Some(provider) = table
                    .get_mut("model_providers")
                    .and_then(toml::Value::as_table_mut)
                    .and_then(|providers| providers.get_mut(&active))
                    .and_then(toml::Value::as_table_mut)
                {
                    provider.insert("model_catalog_url".into(), url.clone().into());
                }
            } else if !enabled && url_enabled {
                let active = table
                    .get("model_provider")
                    .and_then(toml::Value::as_str)
                    .unwrap_or("openai")
                    .to_owned();
                if let Some(provider) = table
                    .get_mut("model_providers")
                    .and_then(toml::Value::as_table_mut)
                    .and_then(|providers| providers.get_mut(&active))
                    .and_then(toml::Value::as_table_mut)
                {
                    provider.remove("model_catalog_url");
                }
            }
            document.draft = toml::to_string_pretty(&table)
                .ok()
                .filter(|text| text != &next_raw);
        }
        document.revision = next_rev;
        Ok((json!({"revision":next_rev,"action_summary":{}}), changed))
    }

    fn antigravity_action(&mut self, app: &App, p: &Value, rev: u64) -> Reply {
        let payload = &p["action"]["payload"];
        let normalized = p["action"]["type"]
            .as_str()
            .ok_or(BAD)?
            .trim()
            .to_ascii_lowercase()
            .replace(['.', '-', '/'], "_");
        let action = normalized
            .strip_prefix("antigravity_")
            .unwrap_or(normalized.as_str());
        if matches!(
            action,
            "reset" | "cancel" | "reload" | "restore_defaults" | "restoredefaults"
        ) {
            return self.antigravity_reset_action(rev);
        }
        if action == "api_set" {
            return self.switch_antigravity(app, payload["enabled"].as_bool().ok_or(BAD)?, rev);
        }
        let row = files(&app.home)
            .into_iter()
            .find(|row| row["domain"] == "antigravity" && row["document"] == "config")
            .ok_or(BAD)?;
        let id = row["id"].as_str().ok_or(BAD)?.to_owned();
        if !self.opened.contains_key(&id) {
            let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
            let base = disk(&path)?;
            self.opened.insert(
                id.clone(),
                Document {
                    domain: "antigravity".into(),
                    name: "config".into(),
                    path,
                    language: "json".into(),
                    base,
                    draft: None,
                    revision: rev,
                },
            );
        }
        let doc = self.opened.get_mut(&id).ok_or(BAD)?;
        let current = doc.draft.as_deref().or(doc.base.as_deref()).unwrap_or("");
        let mut config: Value = if current.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(current).map_err(|_| INVALID)?
        };
        if !config.is_object() {
            return Err(INVALID);
        }
        if matches!(action, "set_default_model" | "setdefaultmodel") {
            let model = payload
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .ok_or(("invalid_action", "A model is required"))?;
            let catalog = app.current().antigravity(&app.home);
            let available = catalog["list"].as_array().ok_or(INVALID)?;
            if !available.is_empty()
                && !available
                    .iter()
                    .any(|entry| entry["modelId"].as_str() == Some(model))
            {
                return Err((
                    "invalid_model",
                    "The selected model is not in Antigravity's catalog",
                ));
            }
            let models = config
                .as_object_mut()
                .ok_or(INVALID)?
                .entry("models")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or(INVALID)?;
            models.insert("defaultModelId".into(), model.into());
            let next = serde_json::to_string_pretty(&config).map_err(|_| INVALID)?;
            if !doc.valid(&next) {
                return Err(INVALID);
            }
            let changed = current != next;
            if changed {
                doc.draft = Some(next);
                doc.revision = rev + 1;
            }
            return Ok((
                json!({"revision":rev+u64::from(changed),"domain":"antigravity","document":"config","model":model,"staged":changed}),
                changed,
            ));
        }
        Err((
            "unsupported_action",
            "Unsupported Antigravity client action",
        ))
    }

    fn antigravity_reset_action(&mut self, rev: u64) -> Reply {
        let mut reset_ids = Vec::new();
        let changed = true;
        for (id, document) in &mut self.opened {
            let (domain, _) = canonical_document(&document.domain, &document.name);
            if domain != "antigravity" {
                continue;
            }
            reset_ids.push(id.clone());
            document.draft = None;
        }
        let revision = rev.saturating_add(1);
        for id in &reset_ids {
            if let Some(document) = self.opened.get_mut(id) {
                document.revision = revision;
            }
        }
        self.editors
            .retain(|_, editor| !reset_ids.contains(&editor.id));
        Ok((
            json!({"revision":revision,"domain":"antigravity","action":"reset"}),
            changed,
        ))
    }

    fn surface_toggle(
        &mut self,
        app: &App,
        domain: &str,
        feature: &str,
        enabled: bool,
        rev: u64,
    ) -> Reply {
        let (document, language) = match (domain, feature) {
            ("codex", "standalone_search") => ("config", "toml"),
            ("codex", feature) if feature.ends_with("_use") && feature.len() <= 128 => {
                ("config", "toml")
            }
            ("claude", "nonstream_fallback" | "auto_mode" | "auto_memory") => ("settings", "json"),
            _ => return Err(("unsupported_action", "Unsupported client setting")),
        };
        let row = files(&app.home)
            .into_iter()
            .find(|row| row["domain"] == domain && row["document"] == document)
            .ok_or(BAD)?;
        let id = row["id"].as_str().ok_or(BAD)?.to_owned();
        if !self.opened.contains_key(&id) {
            let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
            let base = disk(&path)?;
            self.opened.insert(
                id.clone(),
                Document {
                    domain: domain.into(),
                    name: document.into(),
                    path,
                    language: language.into(),
                    base,
                    draft: None,
                    revision: rev,
                },
            );
        }
        let doc = self.opened.get_mut(&id).ok_or(BAD)?;
        let base = doc.draft.as_deref().or(doc.base.as_deref()).unwrap_or("");
        let mut raw = match language {
            "toml" => {
                serde_json::to_value(toml::from_str::<toml::Table>(base).map_err(|_| INVALID)?)
                    .map_err(|_| INVALID)?
            }
            _ => {
                if base.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(base).map_err(|_| INVALID)?
                }
            }
        };
        if !raw.is_object() {
            return Err(INVALID);
        }
        match feature {
            "standalone_search" => {
                let provider = raw["model_provider"]
                    .as_str()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or("openai")
                    .to_owned();
                raw.as_object_mut()
                    .ok_or(INVALID)?
                    .entry("model_providers")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or(INVALID)?
                    .entry(provider)
                    .or_insert_with(|| json!({}))["supports_standalone_web_search"] =
                    Value::Bool(enabled);
            }
            "nonstream_fallback" => {
                let env = raw
                    .as_object_mut()
                    .ok_or(INVALID)?
                    .entry("env")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or(INVALID)?;
                if enabled {
                    env.insert(
                        "CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK".into(),
                        "1".into(),
                    );
                } else {
                    env.remove("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK");
                }
            }
            "auto_mode" => {
                let settings = raw.as_object_mut().ok_or(INVALID)?;
                if enabled {
                    settings.remove("disableAutoMode");
                    let mut empty = false;
                    if let Some(permissions) = settings
                        .get_mut("permissions")
                        .and_then(Value::as_object_mut)
                        && permissions.contains_key("disableAutoMode")
                    {
                        permissions.remove("disableAutoMode");
                        empty = permissions.is_empty();
                    }
                    if empty {
                        settings.remove("permissions");
                    }
                } else {
                    settings.insert("disableAutoMode".into(), "disable".into());
                }
            }
            "auto_memory" => {
                let settings = raw.as_object_mut().ok_or(INVALID)?;
                if enabled {
                    settings.remove("autoMemoryEnabled");
                } else {
                    settings.insert("autoMemoryEnabled".into(), false.into());
                }
                if let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) {
                    env.remove("CLAUDE_CODE_DISABLE_AUTO_MEMORY");
                }
            }
            feature if domain == "codex" && feature.ends_with("_use") && feature.len() <= 128 => {
                raw.as_object_mut()
                    .ok_or(INVALID)?
                    .entry("features")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or(INVALID)?
                    .insert(feature.to_owned(), Value::Bool(enabled));
            }
            _ => return Err(("unsupported_action", "Unsupported client setting")),
        }
        let text = if language == "toml" {
            toml::to_string_pretty(
                &serde_json::from_value::<toml::Value>(raw).map_err(|_| INVALID)?,
            )
            .map_err(|_| INVALID)?
        } else {
            serde_json::to_string_pretty(&raw).map_err(|_| INVALID)?
        };
        if !doc.valid(&text) {
            return Err(INVALID);
        }
        let changed = doc.draft.as_deref().or(doc.base.as_deref()).unwrap_or("") != text;
        if changed {
            doc.draft = Some(text);
            doc.revision = rev + 1;
        }
        Ok((
            json!({"revision":rev+u64::from(changed),"domain":domain,"document":document,"staged":changed}),
            changed,
        ))
    }

    fn claude_switch(&mut self, app: &App, feature: &str, enabled: bool, rev: u64) -> Reply {
        let feature = feature.trim().replace(['-', '.'], "_").to_ascii_lowercase();
        if !matches!(
            feature.as_str(),
            "auto_mode"
                | "claude_auto_mode"
                | "nonstream_fallback"
                | "claude_nonstream_fallback"
                | "auto_memory"
                | "claude_auto_memory"
        ) {
            return Err(("invalid_action", "The Claude client switch is invalid"));
        }
        let feature = feature
            .strip_prefix("claude_")
            .unwrap_or(feature.as_str())
            .to_owned();
        let row = files(&app.home)
            .into_iter()
            .find(|row| row["domain"] == "claude" && row["document"] == "settings")
            .ok_or(BAD)?;
        let id = row["id"].as_str().ok_or(BAD)?.to_owned();
        let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
        let current_disk = disk(&path)?;
        let (raw_before, draft_before) = if let Some(document) = self.opened.get(&id) {
            // The switch persists against the last loaded disk document. A
            // separate draft edits stay staged and are never saved here.
            if document.base != current_disk {
                return Err(CONFLICT);
            }
            (
                document.base.clone().unwrap_or_default(),
                document
                    .draft
                    .clone()
                    .unwrap_or_else(|| document.base.clone().unwrap_or_default()),
            )
        } else {
            let raw = current_disk.clone().unwrap_or_default();
            (raw.clone(), raw)
        };
        let parse = |text: &str| -> Result<Value, Failure> {
            if text.trim().is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str::<Value>(text)
                    .ok()
                    .filter(Value::is_object)
                    .ok_or(INVALID)
            }
        };
        let mut raw = parse(&raw_before)?;
        let mut draft = parse(&draft_before)?;
        let apply = |document: &mut Value| -> Result<(), Failure> {
            let settings = document.as_object_mut().ok_or(INVALID)?;
            match feature.as_str() {
                "nonstream_fallback" => {
                    let env = settings
                        .entry("env")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .ok_or(INVALID)?;
                    if enabled {
                        env.insert(
                            "CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK".into(),
                            "1".into(),
                        );
                    } else {
                        env.remove("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK");
                    }
                }
                "auto_memory" => {
                    if enabled {
                        settings.remove("autoMemoryEnabled");
                    } else {
                        settings.insert("autoMemoryEnabled".into(), false.into());
                    }
                    if let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) {
                        env.remove("CLAUDE_CODE_DISABLE_AUTO_MEMORY");
                    }
                }
                "auto_mode" => {
                    if enabled {
                        settings.remove("disableAutoMode");
                        let empty = settings
                            .get_mut("permissions")
                            .and_then(Value::as_object_mut)
                            .is_some_and(|permissions| {
                                if permissions.remove("disableAutoMode").is_some() {
                                    permissions.is_empty()
                                } else {
                                    false
                                }
                            });
                        if empty {
                            settings.remove("permissions");
                        }
                    } else {
                        settings.insert("disableAutoMode".into(), "disable".into());
                    }
                }
                _ => return Err(("invalid_action", "The Claude client switch is invalid")),
            }
            Ok(())
        };
        apply(&mut raw)?;
        apply(&mut draft)?;
        if !support::claude_settings_valid(&raw) {
            return Err(INVALID);
        }
        let raw_text = serde_json::to_string_pretty(&raw).map_err(|_| INVALID)? + "\n";
        let draft_text = serde_json::to_string_pretty(&draft).map_err(|_| INVALID)? + "\n";
        save(&path, &raw_text).map_err(|_| IO)?;
        let base_before = current_disk;
        let document = self.opened.entry(id).or_insert_with(|| Document {
            domain: "claude".into(),
            name: "settings".into(),
            path: path.clone(),
            language: "json".into(),
            base: base_before,
            draft: None,
            revision: rev,
        });
        document.path = path;
        document.base = Some(raw_text.clone());
        document.draft = (draft_text != raw_text).then_some(draft_text);
        document.revision = rev + 1;
        self.claude_raw = Some(raw);
        self.claude_baseline = Some(raw_text.into_bytes());
        self.claude_aux_initialized = true;
        Ok((json!({"revision":rev.saturating_add(1)}), true))
    }

    fn current_claude_desktop(&self, app: &App) -> Result<Value, Failure> {
        let raw = if let Some(document) = self.opened.get("claude.desktop") {
            Some(
                document
                    .draft
                    .as_deref()
                    .or(document.base.as_deref())
                    .unwrap_or_default()
                    .to_owned(),
            )
        } else if claude_desktop_paths(app).1.is_some() {
            document_text(app, self, "clients", "claude_desktop_config")?
        } else {
            None
        };
        match raw.as_deref().map(str::trim) {
            None | Some("") => Ok(json!({})),
            Some(text) => serde_json::from_str::<Value>(text)
                .ok()
                .filter(Value::is_object)
                .ok_or(INVALID),
        }
    }

    fn create_pending_claude_desktop(
        &mut self,
        app: &App,
        body: String,
        rev: u64,
    ) -> Result<(), Failure> {
        validate_claude_desktop_meta(app)?;
        let (meta_path, _) = claude_desktop_paths(app);
        let meta_base = strict_regular_bytes(&meta_path)?;
        let mut meta = match meta_base.as_deref() {
            Some(bytes) => serde_json::from_slice::<Value>(bytes)
                .ok()
                .filter(Value::is_object)
                .ok_or(INVALID)?,
            None => json!({}),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let mut entries = meta["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry.is_object())
            .cloned()
            .collect::<Vec<_>>();
        entries.push(json!({"id":id,"name":"Default"}));
        let root = meta.as_object_mut().ok_or(INVALID)?;
        root.insert("appliedId".into(), id.clone().into());
        root.insert("entries".into(), Value::Array(entries));
        let library = meta_path.parent().ok_or(INVALID)?;
        let path = library.join(format!("{id}.json"));
        let original_path = document_row(app, "claude", "desktop")
            .and_then(|row| row["path"].as_str().map(PathBuf::from))
            .ok_or(BAD)?;
        self.opened.insert(
            "claude.desktop".into(),
            Document {
                domain: "claude".into(),
                name: "desktop".into(),
                path: path.clone(),
                language: "json".into(),
                base: None,
                draft: Some(body),
                revision: rev + 1,
            },
        );
        self.claude_desktop_pending = Some(PendingClaudeDesktop {
            id: "claude.desktop".into(),
            path,
            original_path,
            meta_path,
            meta,
            meta_base,
        });
        Ok(())
    }

    fn stage_claude_desktop_document(
        &mut self,
        app: &App,
        current: &Value,
        next: &Value,
        rev: u64,
    ) -> Result<bool, Failure> {
        let body = serde_json::to_string_pretty(next).map_err(|_| INVALID)? + "\n";
        let pending = self.claude_desktop_pending.clone();
        if pending.is_some() || claude_desktop_paths(app).1.is_none() {
            if let Some(pending) = pending {
                let changed = self
                    .opened
                    .get("claude.desktop")
                    .and_then(|document| document.draft.as_deref())
                    != Some(body.as_str());
                if changed {
                    let document = self.opened.get_mut("claude.desktop").ok_or(BAD)?;
                    document.draft = Some(body);
                    document.revision = rev + 1;
                }
                self.claude_desktop_pending = Some(pending);
                return Ok(changed);
            }
            if next == current {
                return Ok(false);
            }
            self.create_pending_claude_desktop(app, body, rev)?;
            return Ok(true);
        }
        stage_text(
            app,
            self,
            "clients",
            "claude_desktop_config",
            "json",
            &body,
            rev,
        )
    }

    fn claude_json_patch(
        &mut self,
        app: &App,
        domain: &str,
        document: &str,
        payload: &Value,
        rev: u64,
        patch: impl FnOnce(&Value, &Value) -> Result<Value, &'static str>,
    ) -> Reply {
        let (canonical_domain, canonical_name) = canonical_document(domain, document);
        let desktop = canonical_domain == "claude" && canonical_name == "desktop";
        let current = if desktop {
            self.current_claude_desktop(app)?
        } else {
            match document_text(app, self, domain, document)? {
                Some(text) if !text.trim().is_empty() => serde_json::from_str::<Value>(&text)
                    .ok()
                    .filter(Value::is_object)
                    .ok_or(INVALID)?,
                _ => json!({}),
            }
        };
        let next = patch(&current, payload).map_err(|message| ("invalid_action", message))?;
        let changed = if desktop {
            self.stage_claude_desktop_document(app, &current, &next, rev)?
        } else {
            let body = serde_json::to_string_pretty(&next).map_err(|_| INVALID)? + "\n";
            stage_text(app, self, domain, document, "json", &body, rev)?
        };
        Ok((
            json!({
                "revision":rev + u64::from(changed),
                "domain":"claude",
                "document":if desktop { "desktop" } else { document },
                "staged":changed
            }),
            changed,
        ))
    }

    fn claude_structured_settings(&mut self, app: &App, payload: &Value, rev: u64) -> Reply {
        self.claude_json_patch(
            app,
            "claude",
            "settings",
            payload,
            rev,
            |current, payload| {
                support::claude_structured_patch(current, payload)
                    .map_err(|_| "The Claude settings patch is invalid")
            },
        )
    }

    fn claude_deployment_action(
        &mut self,
        app: &App,
        payload: &Value,
        select: bool,
        rev: u64,
    ) -> Reply {
        self.claude_json_patch(
            app,
            "claude",
            "settings",
            payload,
            rev,
            |current, payload| {
                let empty = json!({});
                let data = if payload.is_null() { &empty } else { payload };
                let deployment = data.get("deployment").unwrap_or(data);
                if select {
                    support::claude_select_deployment(current, deployment)
                } else {
                    support::claude_patch_deployment(current, deployment)
                }
            },
        )
    }

    fn claude_reset_action(&mut self, rev: u64) -> Reply {
        let pending = self.claude_desktop_pending.take();
        let pending_id = pending.as_ref().map(|pending| pending.id.as_str());
        let mut changed = pending.is_some();
        let mut reset_ids = Vec::new();
        for (id, document) in &mut self.opened {
            let (domain, name) = canonical_document(&document.domain, &document.name);
            if domain != "claude" || !matches!(name.as_str(), "settings" | "desktop" | "developer")
            {
                continue;
            }
            reset_ids.push(id.clone());
            changed |= document.draft.take().is_some();
            if pending_id == Some(id.as_str())
                && let Some(pending) = &pending
            {
                document.path = pending.original_path.clone();
                document.base = None;
                document.draft = None;
            }
        }
        let revision = rev + u64::from(changed);
        for id in &reset_ids {
            if let Some(document) = self.opened.get_mut(id) {
                document.revision = revision;
            }
        }
        self.editors
            .retain(|_, editor| !reset_ids.contains(&editor.id));
        Ok((
            json!({"revision":revision,"domain":"claude","action":"reset"}),
            changed,
        ))
    }

    fn claude_desktop_patch_action(&mut self, app: &App, payload: &Value, rev: u64) -> Reply {
        self.claude_json_patch(
            app,
            "clients",
            "claude_desktop_config",
            payload,
            rev,
            |current, payload| {
                support::claude_desktop_patch(current, payload)
                    .map_err(|_| "The Claude settings patch is invalid")
            },
        )
    }

    fn claude_developer_patch_action(&mut self, app: &App, payload: &Value, rev: u64) -> Reply {
        self.claude_json_patch(
            app,
            "clients",
            "claude_desktop_developer",
            payload,
            rev,
            |current, payload| {
                support::claude_developer_patch(current, payload)
                    .map_err(|_| "The Claude settings patch is invalid")
            },
        )
    }

    fn claude_desktop_models_patch_action(
        &mut self,
        app: &App,
        payload: &Value,
        rev: u64,
    ) -> Reply {
        self.claude_json_patch(
            app,
            "clients",
            "claude_desktop_config",
            payload,
            rev,
            |current, payload| {
                support::claude_desktop_models_patch(current, payload)
                    .map_err(|_| "The Claude settings patch is invalid")
            },
        )
    }

    pub(crate) fn dirty(&self, domain: &str) -> bool {
        (domain == "claude" && self.claude_desktop_pending.is_some())
            || self
                .opened
                .values()
                .any(|document| document.domain == domain && document.draft.is_some())
    }

    pub(crate) fn package_validate(
        app: &App,
        domain: &str,
        payload: &Value,
        revision: u64,
    ) -> Result<(), Failure> {
        let mut documents = Self::default();
        documents.package_import(app, domain, payload, revision)
    }

    pub(crate) fn package_export(&self, app: &App, domain: &str) -> Result<Value, Failure> {
        match domain {
            "codex" => {
                let config = source(app, self, "config", &Value::Null)?;
                let auth = source(app, self, "auth", &Value::Null)?;
                Ok(json!({"domain":"codex","config_text":config,"auth_text":auth}))
            }
            "claude" => {
                let listed = files(&app.home);
                let read_document = |name: &str| -> Result<Option<Value>, Failure> {
                    let Some(row) = listed
                        .iter()
                        .find(|row| row["client"] == "claude" && row["document"] == name)
                    else {
                        return Ok(None);
                    };
                    let id = row["id"].as_str().ok_or(BAD)?;
                    let path = Path::new(row["path"].as_str().ok_or(BAD)?);
                    let raw = self
                        .opened
                        .get(id)
                        .and_then(|document| {
                            document.draft.clone().or_else(|| document.base.clone())
                        })
                        .or(disk(path)?)
                        .unwrap_or_else(|| "{}".into());
                    let value: Value = if raw.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&raw).map_err(|_| INVALID)?
                    };
                    if !value.is_object() {
                        return Err(INVALID);
                    }
                    Ok(Some(value))
                };
                let settings = read_document("settings")?.ok_or(BAD)?;
                if !settings.is_object() {
                    return Err(INVALID);
                }
                let mut package = json!({"domain":"claude","settings":settings});
                if let Some(config) = read_document("desktop")? {
                    package["desktop"] = json!({"config":config});
                }
                if let Some(developer) = read_document("developer")? {
                    package["developer"] = developer;
                }
                Ok(package)
            }
            _ => Err(BAD),
        }
    }

    pub(crate) fn package_import(
        &mut self,
        app: &App,
        domain: &str,
        payload: &Value,
        revision: u64,
    ) -> Result<(), Failure> {
        let values: Vec<(&str, &str, String)> = match domain {
            "codex" => {
                if payload
                    .as_object()
                    .is_none_or(|row| row.len() != 3 || payload["domain"] != "codex")
                {
                    return Err(INVALID);
                }
                let config = payload["config_text"]
                    .as_str()
                    .filter(|s| s.len() <= 6 * 1024 * 1024)
                    .ok_or(INVALID)?;
                let auth = payload["auth_text"]
                    .as_str()
                    .filter(|s| s.len() <= 6 * 1024 * 1024)
                    .ok_or(INVALID)?;
                let table: toml::Table = toml::from_str(config).map_err(|_| INVALID)?;
                let auth_value: Value = serde_json::from_str(auth).map_err(|_| INVALID)?;
                if !auth_value.is_object() {
                    return Err(INVALID);
                }
                vec![
                    (
                        "config",
                        "toml",
                        toml::to_string_pretty(&table).map_err(|_| INVALID)?,
                    ),
                    (
                        "auth",
                        "json",
                        serde_json::to_string_pretty(&auth_value).map_err(|_| INVALID)?,
                    ),
                ]
            }
            "claude" => {
                if payload.as_object().is_none_or(|row| {
                    row.get("domain").is_none_or(|domain| domain != "claude")
                        || row.keys().any(|key| {
                            !matches!(
                                key.as_str(),
                                "domain" | "settings" | "desktop" | "developer"
                            )
                        })
                }) {
                    return Err(INVALID);
                }
                let settings = payload
                    .get("settings")
                    .filter(|v| v.is_object())
                    .ok_or(INVALID)?;
                let mut values = vec![(
                    "settings",
                    "json",
                    serde_json::to_string_pretty(settings).map_err(|_| INVALID)?,
                )];
                if let Some(desktop) = payload.get("desktop") {
                    if desktop.as_object().is_none_or(|row| row.len() != 1)
                        || !desktop["config"].is_object()
                    {
                        return Err(INVALID);
                    }
                    values.push((
                        "desktop",
                        "json",
                        serde_json::to_string_pretty(&desktop["config"]).map_err(|_| INVALID)?,
                    ));
                }
                if let Some(developer) = payload.get("developer") {
                    if !developer.is_object() {
                        return Err(INVALID);
                    }
                    values.push((
                        "developer",
                        "json",
                        serde_json::to_string_pretty(developer).map_err(|_| INVALID)?,
                    ));
                }
                values
            }
            _ => return Err(BAD),
        };

        let mut staged = Vec::new();
        for (document, language, text) in values {
            let row = files(&app.home)
                .into_iter()
                .find(|row| {
                    row["document"] == document
                        && (row["domain"] == domain
                            || domain == "claude" && row["client"] == "claude")
                })
                .ok_or(BAD)?;
            let id = row["id"].as_str().ok_or(BAD)?.to_owned();
            let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
            let base = self
                .opened
                .get(&id)
                .map(|document| document.base.clone())
                .unwrap_or(disk(&path)?);
            let check = Document {
                domain: domain.into(),
                name: document.into(),
                path: path.clone(),
                language: language.into(),
                base: base.clone(),
                draft: None,
                revision,
            };
            if !check.valid(&text) {
                return Err(INVALID);
            }
            staged.push((
                id,
                Document {
                    domain: domain.into(),
                    name: document.into(),
                    path,
                    language: language.into(),
                    base: base.clone(),
                    draft: (base.as_deref() != Some(text.as_str())).then_some(text),
                    revision: revision + 1,
                },
            ));
        }
        for (id, document) in staged {
            self.opened.insert(id, document);
        }
        self.editors.clear();
        Ok(())
    }

    pub fn run(&mut self, app: &App, session: &str, m: &str, p: &Value, rev: u64) -> Option<Reply> {
        let action_type = p["action"]["type"]
            .as_str()
            .map(|value| {
                value
                    .trim()
                    .replace(['-', '.', '/'], "_")
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        if m == "dispatch" && p["action"]["domain"] == "clients" {
            let raw_kind = action_type
                .strip_prefix("clients_")
                .unwrap_or(action_type.as_str());
            if matches!(
                raw_kind,
                "reset" | "cancel" | "reload" | "restore_defaults" | "restoredefaults"
            ) {
                return Some(self.clients_reset_action(rev));
            }
        }
        if m == "dispatch" && p["action"]["domain"] == "codex" {
            if matches!(
                action_type.as_str(),
                "use_direct_api" | "codex_use_direct_api"
            ) {
                return Some(self.use_direct_api(app, "codex", &p["action"]["payload"], rev));
            }
            if matches!(
                p["action"]["type"].as_str(),
                Some("codex_image_context_set" | "codex_image_context")
            ) {
                return Some(self.codex_image_context_action(app, p, rev));
            }
            if action_type == "codex_model_catalog_set" {
                return Some((|| {
                    let enabled = p["action"]["payload"]["enabled"].as_bool().ok_or((
                        "invalid_action",
                        "The Codex model catalog switch is invalid",
                    ))?;
                    self.set_codex_model_catalog(app, enabled, rev)
                })());
            }
            if action_type == "client_feature_set" {
                return Some((|| {
                    let feature = p["action"]["payload"]["feature"].as_str().ok_or(BAD)?;
                    let enabled = p["action"]["payload"]["enabled"].as_bool().ok_or(BAD)?;
                    self.surface_toggle(app, "codex", feature, enabled, rev)
                })());
            }
            return Some(self.codex_action(app, p, rev));
        }
        if m == "dispatch" && p["action"]["domain"] == "claude" {
            if matches!(
                action_type.as_str(),
                "use_direct_api" | "claude_use_direct_api"
            ) {
                return Some(self.use_direct_api(app, "claude", &p["action"]["payload"], rev));
            }
            if matches!(
                action_type.as_str(),
                "select_deployment" | "selectdeployment"
            ) {
                return Some(self.claude_deployment_action(
                    app,
                    &p["action"]["payload"],
                    true,
                    rev,
                ));
            }
            if matches!(action_type.as_str(), "patch_deployment" | "patchdeployment") {
                return Some(self.claude_deployment_action(
                    app,
                    &p["action"]["payload"],
                    false,
                    rev,
                ));
            }
            if matches!(action_type.as_str(), "reset" | "cancel" | "reload") {
                return Some(self.claude_reset_action(rev));
            }
            if matches!(
                action_type.as_str(),
                "set" | "patch" | "claude_set" | "claude_patch" | "claude_settings_set"
            ) {
                return Some(self.claude_structured_settings(app, &p["action"]["payload"], rev));
            }
            if matches!(
                action_type.as_str(),
                "desktop_patch" | "desktoppatch" | "claude_desktop_patch"
            ) {
                return Some(self.claude_desktop_patch_action(app, &p["action"]["payload"], rev));
            }
            if matches!(
                action_type.as_str(),
                "developer_patch" | "developerpatch" | "claude_developer_patch"
            ) {
                return Some(self.claude_developer_patch_action(app, &p["action"]["payload"], rev));
            }
            if matches!(
                action_type.as_str(),
                "desktop_models_patch" | "desktopmodelspatch" | "claude_desktop_models_patch"
            ) {
                return Some(self.claude_desktop_models_patch_action(
                    app,
                    &p["action"]["payload"],
                    rev,
                ));
            }
            if matches!(
                action_type.as_str(),
                "claude_models_set" | "claudemodelsset" | "claude_models" | "claudemodels"
            ) {
                return Some(self.claude_models_set_action(app, &p["action"]["payload"], rev));
            }
            if matches!(
                action_type.as_str(),
                "claude_auto_mode_set"
                    | "claudeautomodeset"
                    | "auto_mode_set"
                    | "automodeset"
                    | "claude_auto_memory_set"
                    | "claudeautomemoryset"
                    | "auto_memory_set"
                    | "automemoryset"
                    | "claude_nonstream_fallback_set"
                    | "claudenonstreamfallbackset"
                    | "nonstream_fallback_set"
                    | "nonstreamfallbackset"
            ) {
                let feature =
                    if action_type.contains("auto_memory") || action_type.contains("automemory") {
                        "auto_memory"
                    } else if action_type.contains("nonstream") {
                        "nonstream_fallback"
                    } else {
                        "auto_mode"
                    };
                let enabled = match p["action"]["payload"]["enabled"].as_bool() {
                    Some(enabled) => enabled,
                    None => {
                        return Some(Err((
                            "invalid_action",
                            "The Claude client switch is invalid",
                        )));
                    }
                };
                return Some(self.claude_switch(app, feature, enabled, rev));
            }
            if action_type == "client_feature_set" {
                return Some((|| {
                    let feature = p["action"]["payload"]["feature"].as_str().ok_or(BAD)?;
                    let enabled = p["action"]["payload"]["enabled"].as_bool().ok_or(BAD)?;
                    self.claude_switch(app, feature, enabled, rev)
                })());
            }
            return Some(self.claude_action(app, p, rev));
        }
        if m == "dispatch" && p["action"]["domain"] == "antigravity" {
            return Some(self.antigravity_action(app, p, rev));
        }
        let domain = p["domain"].as_str().unwrap_or("");
        let id = p["editor_token"].as_str().unwrap_or("");
        if m == "editor" && (DOMAINS.contains(&domain) || self.editors.contains_key(id)) {
            return Some(self.editor(app, session, p, rev));
        }
        let list = p["domains"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_else(|| vec![domain]);
        if !list.iter().any(|d| DOMAINS.contains(d)) {
            return None;
        }
        if !list.iter().all(|d| DOMAINS.contains(d)) {
            return match m {
                "apply" | "reload" => {
                    Some(Err(("invalid_domain", "Apply client documents separately")))
                }
                _ => None,
            };
        }
        match m {
            "apply" => Some((|| {
                let writing_antigravity = list.contains(&"antigravity")
                    && self
                        .opened
                        .get("antigravity.config")
                        .is_some_and(|doc| doc.draft.is_some());
                if list.contains(&"antigravity")
                    && self.antigravity_validation(app)?["valid"] == false
                {
                    return Err(("validation_failed", "Fix the validation errors"));
                }
                if list.contains(&"codex") && !self.validate_codex(app) {
                    return Err(("validation_failed", "Fix the validation errors"));
                }
                if list.contains(&"claude") {
                    self.merge_claude_plugin_fields_before_apply(app)?;
                }
                let (mut value, mut changed) = self.commit(&list, m, p, rev)?;
                if writing_antigravity {
                    self.clear_unowned_antigravity_restore(app);
                }
                if list.contains(&"claude") {
                    self.refresh_claude_baseline(app);
                }
                if list.contains(&"codex") {
                    let synced = self.sync_codex_image_context_mcp(app, rev).unwrap_or(false);
                    if synced {
                        changed = true;
                        value["revision"] = json!(rev.saturating_add(1));
                    }
                }
                Ok((value, changed))
            })()),
            "reload" => Some((|| {
                let result = self.commit(&list, m, p, rev)?;
                if list.contains(&"codex") {
                    self.codex_validation_issues.clear();
                }
                if list.contains(&"claude") {
                    self.refresh_claude_baseline(app);
                }
                Ok(result)
            })()),
            "validate" if domain == "antigravity" => Some(
                self.antigravity_validation(app)
                    .map(|summary| (json!({"validate":summary}), false)),
            ),
            "validate" if domain == "codex" => {
                let valid = self.validate_codex(app);
                Some(Ok((
                    json!({"validate":{"valid":valid,"issues":self.codex_validation_issues}}),
                    false,
                )))
            }
            "validate" => Some(Ok((json!({"validate":{"valid":true,"issues":[]}}), false))),
            _ => None,
        }
    }
    fn codex_action(&mut self, app: &App, p: &Value, rev: u64) -> Reply {
        let action = &p["action"];
        let action_type = action["type"]
            .as_str()
            .ok_or(BAD)?
            .trim()
            .replace(['-', '.', '/'], "_")
            .to_ascii_lowercase();
        let raw_kind = action_type
            .strip_prefix("codex_")
            .unwrap_or(action_type.as_str());
        let kind = match raw_kind {
            "uselocalapi" => "use_local_api",
            "leavelocalapi" => "leave_local_api",
            other => other,
        };
        let empty = json!({});
        let payload = if action["payload"].is_null() {
            &empty
        } else {
            &action["payload"]
        };
        if !payload.is_object() {
            return Err(("invalid_action", "payload must be an object"));
        }
        if matches!(kind, "reset" | "cancel" | "reload" | "restore_defaults") {
            return self.codex_reset_action(rev);
        }
        if matches!(kind, "search_set" | "search") {
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or(("invalid_action", "The Codex search switch is invalid"))?;
            let config_text = source(app, self, "config", payload)?;
            if config_text.len() > 6 * 1024 * 1024 {
                return Err(INVALID);
            }
            let mut config: toml::Table = toml::from_str(&config_text).map_err(|_| INVALID)?;
            let provider = config
                .get("model_provider")
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .filter(|provider| !provider.is_empty())
                .ok_or((
                    "invalid_action",
                    "The selected Codex provider has no editable row",
                ))?
                .to_owned();
            {
                let providers = config
                    .get_mut("model_providers")
                    .and_then(toml::Value::as_table_mut)
                    .ok_or((
                        "invalid_action",
                        "The selected Codex provider has no editable row",
                    ))?;
                let row = providers
                    .get_mut(&provider)
                    .and_then(toml::Value::as_table_mut)
                    .ok_or((
                        "invalid_action",
                        "The selected Codex provider has no editable row",
                    ))?;
                row.insert(
                    "supports_standalone_web_search".to_owned(),
                    toml::Value::Boolean(enabled),
                );
            }
            if enabled {
                config.insert(
                    "web_search".to_owned(),
                    toml::Value::String("live".to_owned()),
                );
            } else {
                config.remove("web_search");
            }
            if !support::codex_config_valid(&config) {
                return Err(INVALID);
            }
            let next = toml::to_string_pretty(&config).map_err(|_| INVALID)?;
            let changed = stage_text(app, self, "codex", "config", "toml", &next, rev)?;
            return Ok((
                json!({
                    "revision": rev + u64::from(changed),
                    "domain": "codex",
                    "action": kind,
                    "standalone_search": enabled,
                    "staged": changed
                }),
                changed,
            ));
        }
        if kind == "feature_set" {
            let feature = payload
                .get("feature")
                .and_then(Value::as_str)
                .filter(|feature| feature.ends_with("_use") && feature.len() <= 128)
                .ok_or(("invalid_action", "The Codex feature switch is invalid"))?;
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or(("invalid_action", "The Codex feature switch is invalid"))?;
            let config_text = source(app, self, "config", payload)?;
            if config_text.len() > 6 * 1024 * 1024 {
                return Err(INVALID);
            }
            let mut config: toml::Table = toml::from_str(&config_text).map_err(|_| INVALID)?;
            apply_codex_feature_switch(app, &mut config, feature, enabled)?;
            if !support::codex_config_valid(&config) {
                return Err(INVALID);
            }
            let next = toml::to_string_pretty(&config).map_err(|_| INVALID)?;
            let changed = stage_text(app, self, "codex", "config", "toml", &next, rev)?;
            return Ok((
                json!({
                    "revision": rev + u64::from(changed),
                    "domain": "codex",
                    "action": "feature_set",
                    "feature": feature,
                    "enabled": enabled,
                    "staged": changed
                }),
                changed,
            ));
        }
        if matches!(kind, "patch" | "select_model") {
            let current_config_text = source(app, self, "config", payload)?;
            let current_auth_text = source(app, self, "auth", payload)?;
            if current_config_text.len() > 6 * 1024 * 1024
                || current_auth_text.len() > 6 * 1024 * 1024
            {
                return Err(INVALID);
            }
            let raw_edit = payload.get("config_text").is_some()
                || payload.get("auth_text").is_some()
                || payload.get("raw_toml").is_some()
                || payload.get("raw_json").is_some();
            let next_config_text;
            let next_auth_text;
            let config: toml::Table;
            let auth: Value;
            if raw_edit {
                next_config_text = payload
                    .get("config_text")
                    .or_else(|| payload.get("raw_toml"))
                    .map(|value| value.as_str().ok_or(INVALID))
                    .transpose()?
                    .unwrap_or(current_config_text.as_str())
                    .to_owned();
                next_auth_text = payload
                    .get("auth_text")
                    .or_else(|| payload.get("raw_json"))
                    .map(|value| value.as_str().ok_or(INVALID))
                    .transpose()?
                    .unwrap_or(current_auth_text.as_str())
                    .to_owned();
                config = toml::from_str(&next_config_text).map_err(|_| INVALID)?;
                auth = if next_auth_text.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&next_auth_text).map_err(|_| INVALID)?
                };
                if !auth.is_object() || !support::codex_config_valid(&config) {
                    return Err(INVALID);
                }
            } else {
                let patch = if kind == "select_model" {
                    json!({"litellm_model": payload["selection"].clone()})
                } else {
                    payload.clone()
                };
                let (updated_config, updated_auth, parsed_config, parsed_auth) =
                    apply_codex_structured_patch_text(
                        app,
                        &current_config_text,
                        &current_auth_text,
                        &patch,
                    )?;
                next_config_text = updated_config;
                next_auth_text = updated_auth;
                config = parsed_config;
                auth = parsed_auth;
                if !support::codex_config_valid(&config) {
                    return Err(CODEX_PATCH_INVALID);
                }
            }
            let changed = self.stage_codex_pair(
                app,
                &next_config_text,
                &next_auth_text,
                &config,
                &auth,
                rev,
            )?;
            let selected_provider = config
                .get("model_provider")
                .and_then(toml::Value::as_str)
                .unwrap_or("");
            return Ok((
                json!({
                    "revision": rev + u64::from(changed),
                    "domain": "codex",
                    "action": kind,
                    "selected_provider": selected_provider,
                    "staged": changed
                }),
                changed,
            ));
        }
        if !matches!(kind, "use_local_api" | "leave_local_api") {
            return Err(("unsupported_action", "Unsupported Codex client action"));
        }
        let config_text = source(app, self, "config", payload)?;
        let auth_text = source(app, self, "auth", payload)?;
        if config_text.len() > 6 * 1024 * 1024 || auth_text.len() > 6 * 1024 * 1024 {
            return Err(INVALID);
        }
        let (staged_config, staged_auth, config, auth) = if kind == "use_local_api" {
            self.codex_adopt_local_api(
                app,
                &config_text,
                &auth_text,
                payload.get("model").and_then(Value::as_str),
            )?
        } else {
            let Some(connection) = read_codex_direct_connection(app) else {
                return Ok((
                    json!({"revision":rev,"domain":"codex","action":kind,"staged":false}),
                    false,
                ));
            };
            Self::codex_apply_direct_connection(app, &config_text, &auth_text, &connection)?
        };
        let staged =
            self.stage_codex_pair(app, &staged_config, &staged_auth, &config, &auth, rev)?;
        let selected_provider = config
            .get("model_provider")
            .and_then(toml::Value::as_str)
            .ok_or(INVALID)?;
        Ok((
            json!({"revision":rev + u64::from(staged),"domain":"codex","action":kind,"selected_provider":selected_provider,"staged":staged}),
            staged,
        ))
    }

    fn stage_codex_pair(
        &mut self,
        app: &App,
        config_text: &str,
        auth_text: &str,
        config: &toml::Table,
        auth: &Value,
        rev: u64,
    ) -> Result<bool, Failure> {
        if !auth.is_object() || !support::codex_config_valid(config) {
            return Err(INVALID);
        }
        let mut staged = false;
        for (document, language, text) in
            [("config", "toml", config_text), ("auth", "json", auth_text)]
        {
            let row = files(&app.home)
                .into_iter()
                .find(|row| row["domain"] == "codex" && row["document"] == document)
                .ok_or(BAD)?;
            let id = row["id"].as_str().ok_or(BAD)?.to_owned();
            if !self.opened.contains_key(&id) {
                let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
                let base = disk(&path)?;
                self.opened.insert(
                    id.clone(),
                    Document {
                        domain: "codex".into(),
                        name: document.into(),
                        path,
                        language: language.into(),
                        base,
                        draft: None,
                        revision: rev,
                    },
                );
            }
            let doc = self.opened.get_mut(&id).ok_or(BAD)?;
            if !doc.valid(text) {
                return Err(INVALID);
            }
            if doc
                .draft
                .as_deref()
                .unwrap_or_else(|| doc.base.as_deref().unwrap_or(""))
                != text
            {
                doc.draft = Some(text.to_owned());
                doc.revision = rev + 1;
                staged = true;
            }
        }
        Ok(staged)
    }

    fn codex_reset_action(&mut self, rev: u64) -> Reply {
        let mut reset_ids = Vec::new();
        let changed = true;
        for (id, document) in &mut self.opened {
            let (domain, name) = canonical_document(&document.domain, &document.name);
            if domain != "codex" || !matches!(name.as_str(), "config" | "auth") {
                continue;
            }
            reset_ids.push(id.clone());
            document.draft = None;
        }
        let revision = rev.saturating_add(1);
        for id in &reset_ids {
            if let Some(document) = self.opened.get_mut(id) {
                document.revision = revision;
            }
        }
        self.editors
            .retain(|_, editor| !reset_ids.contains(&editor.id));
        Ok((
            json!({"revision":revision,"domain":"codex","action":"reset"}),
            changed,
        ))
    }

    fn clients_reset_action(&mut self, rev: u64) -> Reply {
        let mut reset_ids = Vec::new();
        let changed = true;
        for (id, document) in &mut self.opened {
            let (domain, _) = canonical_document(&document.domain, &document.name);
            if domain != "clients" {
                continue;
            }
            reset_ids.push(id.clone());
            document.draft = None;
        }
        let revision = rev.saturating_add(1);
        for id in &reset_ids {
            if let Some(document) = self.opened.get_mut(id) {
                document.revision = revision;
            }
        }
        self.editors
            .retain(|_, editor| !reset_ids.contains(&editor.id));
        Ok((
            json!({"revision":revision,"domain":"clients","action":"reset"}),
            changed,
        ))
    }
    fn claude_published_model_id(&self, app: &App, settings: &Value, model: &str) -> String {
        let model = model.trim();
        let named = settings.pointer("/modelPicker/replaceBuiltInOptions")
            == Some(&Value::Bool(true))
            || self.claude_model_list_plugin_owns(app, settings);
        if !named || model.is_empty() {
            return model.to_owned();
        }
        let listing = app.current().listing_base("/models", true);
        let wanted = model.strip_suffix("[1m]").unwrap_or(model);
        for row in listing["data"].as_array().into_iter().flatten() {
            if row["type"] != "model" {
                continue;
            }
            let Some(public) = row["id"].as_str() else {
                continue;
            };
            let window = row["max_input_tokens"].as_u64();
            let (computed, _) = crate::catalog::claude_picker(public, window);
            let alias = row["claude_alias"].as_str().unwrap_or(&computed);
            if public == wanted
                || computed == wanted
                || computed.strip_suffix("[1m]").unwrap_or(&computed) == wanted
                || alias == model
                || alias.strip_suffix("[1m]").unwrap_or(alias) == wanted
            {
                return alias.to_owned();
            }
        }
        model.to_owned()
    }

    fn claude_action_settings(&self, app: &App, payload: &Value) -> Result<Value, Failure> {
        let text = if let Some(value) = payload.get("settings_text") {
            value.as_str().ok_or(BAD)?.to_owned()
        } else {
            document_text(app, self, "claude", "settings")?.unwrap_or_else(|| "{}".into())
        };
        if text.len() > 6 * 1024 * 1024 {
            return Err(INVALID);
        }
        let value: Value = if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).map_err(|_| INVALID)?
        };
        value.is_object().then_some(value).ok_or(INVALID)
    }

    fn adopt_claude_code_local(
        &mut self,
        app: &App,
        settings: &Value,
        model: Option<&str>,
        backup: &Path,
        rev: u64,
    ) -> Result<bool, Failure> {
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        let base_url = claude_messages_base(&endpoint);
        let key = local_api_key(&app.current().doc).ok_or(LOCAL_KEY_UNAVAILABLE)?;
        let mut root = settings.as_object().cloned().ok_or(INVALID)?;
        let mut env = match root.get("env") {
            Some(value) => value.as_object().cloned().ok_or(INVALID)?,
            None => serde_json::Map::new(),
        };
        let already_local = env
            .get("ANTHROPIC_BASE_URL")
            .and_then(Value::as_str)
            .is_some_and(|value| local_claude_endpoint(value, &endpoint))
            && env
                .get("ANTHROPIC_AUTH_TOKEN")
                .and_then(Value::as_str)
                .map(str::trim)
                == Some(key.as_str());
        if !already_local {
            store_claude_connection(backup, &claude_code_remembered(settings))?;
        }
        env.insert("ANTHROPIC_BASE_URL".into(), base_url.into());
        env.remove("ANTHROPIC_API_KEY");
        env.insert("ANTHROPIC_AUTH_TOKEN".into(), key.into());
        let requested = model.map(str::trim).unwrap_or_default();
        if !requested.is_empty() {
            let published = {
                let current = Value::Object(root.clone());
                self.claude_published_model_id(app, &current, requested)
            };
            env.insert("ANTHROPIC_MODEL".into(), published.clone().into());
            root.insert("model".into(), published.into());
        } else if let Some(existing) = env
            .get("ANTHROPIC_MODEL")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let published = {
                let current = Value::Object(root.clone());
                self.claude_published_model_id(app, &current, &existing)
            };
            env.insert("ANTHROPIC_MODEL".into(), published.clone().into());
            root.insert("model".into(), published.into());
        }
        root.insert("env".into(), Value::Object(env));
        let candidate = Value::Object(root);
        if !support::claude_settings_valid(&candidate) {
            return Err(INVALID);
        }
        let body = serde_json::to_string_pretty(&candidate).map_err(|_| INVALID)? + "\n";
        stage_text(app, self, "claude", "settings", "json", &body, rev)
    }

    fn adopt_claude_desktop_local(
        &mut self,
        app: &App,
        current: &Value,
        backup: &Path,
        rev: u64,
    ) -> Result<bool, Failure> {
        let endpoint = app.proxy_endpoint.lock().unwrap().clone();
        let base_url = claude_messages_base(&endpoint);
        let key = local_api_key(&app.current().doc).ok_or(LOCAL_KEY_UNAVAILABLE)?;
        let current_key = current
            .get("inferenceGatewayApiKey")
            .and_then(Value::as_str)
            .map(str::trim);
        let already_local = current
            .get("inferenceGatewayBaseUrl")
            .and_then(Value::as_str)
            .is_some_and(|url| local_claude_endpoint(url, &endpoint))
            && current_key.is_some_and(|key| {
                key == local_api_key(&app.current().doc).unwrap_or_default()
                    || key.starts_with("__sealed__:")
            });
        if !already_local {
            store_claude_connection(backup, &claude_desktop_remembered(current))?;
        }
        let mut next = current.as_object().cloned().ok_or(INVALID)?;
        next.insert("inferenceProvider".into(), "gateway".into());
        next.insert("inferenceGatewayBaseUrl".into(), base_url.into());
        next.insert("inferenceGatewayAuthScheme".into(), "bearer".into());
        next.insert("inferenceGatewayApiKey".into(), key.into());
        next.remove("inferenceModels");
        let next = Value::Object(next);
        if !support::claude_desktop_valid(&next) {
            return Err(INVALID);
        }
        self.stage_claude_desktop_document(app, current, &next, rev)
    }

    fn claude_models_set_action(&mut self, app: &App, payload: &Value, rev: u64) -> Reply {
        let client = match payload.get("client") {
            None | Some(Value::Null) => "claudeCode",
            Some(Value::String(client))
                if matches!(client.as_str(), "claudeCode" | "claudeDesktop") =>
            {
                client.as_str()
            }
            Some(_) => {
                return Err((
                    "invalid_action",
                    "The requested Claude client is unavailable",
                ));
            }
        };
        let enabled = match payload
            .get("enabled")
            .or_else(|| payload.get("model_list_enabled"))
        {
            Some(Value::Bool(enabled)) => *enabled,
            _ => {
                return Err(("invalid_action", "The Claude model-list switch is invalid"));
            }
        };
        if client == "claudeCode" {
            let current_text = document_text(app, self, "claude", "settings")?.unwrap_or_default();
            let current: Value = if current_text.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&current_text)
                    .ok()
                    .filter(Value::is_object)
                    .ok_or(INVALID)?
            };
            if self.claude_model_list_plugin_owns(app, &current) {
                return Err((
                    "invalid_action",
                    "The model list plugin manages Claude Code's model list; use it to enable or disable synchronization",
                ));
            }
            let mut generated = Vec::new();
            let next = if enabled {
                let Some(models) = claude_code_listing_models(app) else {
                    return Err((
                        "invalid_action",
                        "Mothaw is not running or exposes no models",
                    ));
                };
                if models.is_empty() {
                    return Err((
                        "invalid_action",
                        "Mothaw is not running or exposes no models",
                    ));
                }
                generated = models.iter().map(|row| row.0.clone()).collect();
                claude_code_picker_with_models(app, &current, &models)
            } else {
                let mut next = current.clone();
                if let Some(root) = next.as_object_mut() {
                    root.remove("modelPicker");
                }
                next
            };
            if !support::claude_settings_valid(&next) {
                return Err(INVALID);
            }
            let body = serde_json::to_string_pretty(&next).map_err(|_| INVALID)? + "\n";
            stage_text(app, self, "claude", "settings", "json", &body, rev)?;
            write_generated_claude_models(app, "claudeCode", &generated)?;
            return Ok((
                json!({
                    "revision": rev.saturating_add(1),
                    "domain": "claude",
                    "document": "settings",
                    "staged": true
                }),
                true,
            ));
        }
        let current = self.current_claude_desktop(app)?;
        let next = if enabled {
            let Some(rows) = claude_code_listing_models(app) else {
                return Err((
                    "invalid_action",
                    "Mothaw is not running or exposes no models",
                ));
            };
            let public: Vec<String> = rows.into_iter().map(|row| row.0).collect();
            if public.is_empty() {
                return Err((
                    "invalid_action",
                    "Mothaw is not running or exposes no models",
                ));
            }
            let mut alias_owner: HashMap<String, String> = HashMap::new();
            for name in &public {
                let (alias, tier) = crate::catalog::claude_picker(name, None);
                if tier.is_some() {
                    alias_owner.insert(alias, name.clone());
                }
            }
            let mut accepted: Vec<String> = Vec::new();
            let mut labels: HashMap<String, String> = HashMap::new();
            for name in &public {
                let (alias, tier) = crate::catalog::claude_picker(name, None);
                if tier.is_none() {
                    accepted.push(name.clone());
                } else if alias_owner.get(&alias) == Some(name) {
                    accepted.push(alias.clone());
                    labels.insert(alias, name.clone());
                }
            }
            if accepted.is_empty() {
                return Err((
                    "invalid_action",
                    "Mothaw is not running or exposes no models",
                ));
            }
            support::claude_desktop_set_model_names(&current, &accepted, &labels)
                .map_err(|_| ("invalid_action", "Claude Desktop configuration is invalid"))?
        } else {
            support::claude_desktop_set_model_names(&current, &[], &HashMap::new())
                .map_err(|_| ("invalid_action", "Claude Desktop configuration is invalid"))?
        };
        let staged = self.stage_claude_desktop_document(app, &current, &next, rev)?;
        let recorded = desktop_entry_names(&next);
        write_generated_claude_models(app, "claudeDesktop", &recorded)?;
        Ok((
            json!({
                "revision": rev.saturating_add(1),
                "domain": "claude",
                "document": "desktop",
                "staged": staged || !recorded.is_empty()
            }),
            true,
        ))
    }

    fn claude_action(&mut self, app: &App, p: &Value, rev: u64) -> Reply {
        let action = &p["action"];
        let action_type = action["type"]
            .as_str()
            .ok_or(BAD)?
            .trim()
            .replace(['-', '.', '/'], "_")
            .to_ascii_lowercase();
        let raw_kind = action_type
            .strip_prefix("claude_")
            .unwrap_or(action_type.as_str());
        let kind = match raw_kind {
            "uselocalapi" => "use_local_api",
            "leavelocalapi" => "leave_local_api",
            other => other,
        };
        if !matches!(kind, "use_local_api" | "leave_local_api") {
            return Err(("unsupported_action", "Unsupported Claude client action"));
        }
        let payload = if action["payload"].is_null() {
            json!({})
        } else {
            action["payload"].clone()
        };
        if !payload.is_object() {
            return Err(("invalid_action", "payload must be an object"));
        }
        let client = match payload.get("client") {
            Some(Value::String(client)) if client == "both" => {
                return self.switch_claude_api(app, kind, &payload, rev);
            }
            None | Some(Value::Null) => "claudeCode",
            Some(Value::String(client))
                if matches!(client.as_str(), "claudeCode" | "claudeDesktop") =>
            {
                client.as_str()
            }
            Some(_) => {
                return Err((
                    "unsupported_client",
                    "The requested Claude client is unavailable",
                ));
            }
        };
        self.claude_connection(app, kind, client, &payload, rev)
    }

    fn switch_claude_api(&mut self, app: &App, kind: &str, payload: &Value, rev: u64) -> Reply {
        let desktop = document_row(app, "claude", "desktop").is_some();
        // The pane represents both clients. A single click commits their connection fields together.
        if self.opened.values().any(|doc| {
            doc.domain == "claude"
                && matches!(doc.name.as_str(), "settings" | "desktop")
                && doc.draft.is_some()
        }) {
            return Err(CONFLICT);
        }
        let mut switch = Documents::default();
        for client in ["claudeCode", "claudeDesktop"] {
            if client == "claudeDesktop" && !desktop {
                continue;
            }
            let (_, changed) = switch.claude_connection(app, kind, client, payload, rev)?;
            if !changed
                && kind == "leave_local_api"
                && switch.claude_client_state(app, rev)["clients"][client]["uses_yrapi_api"] == true
            {
                return Err((
                    "missing_direct_connection",
                    "No previous connection found. Edit the direct API first.",
                ));
            }
        }
        switch.merge_claude_plugin_fields_before_apply(app)?;
        let (_, changed) = switch.commit(&["claude"], "apply", &json!({"revision":rev}), rev)?;
        if changed {
            self.opened.retain(|_, doc| {
                doc.domain != "claude" || !matches!(doc.name.as_str(), "settings" | "desktop")
            });
            self.refresh_claude_baseline(app);
        }
        Ok((
            json!({"revision":rev + u64::from(changed),"applied":true}),
            changed,
        ))
    }

    fn claude_connection(
        &mut self,
        app: &App,
        kind: &str,
        client: &str,
        payload: &Value,
        rev: u64,
    ) -> Reply {
        let code_backup = app
            .runtime
            .join("client-state/claude-direct-connection.json");
        let desktop_backup = app
            .runtime
            .join("client-state/claude-desktop-direct-connection.json");
        if kind == "use_local_api" {
            let changed = if client == "claudeDesktop" {
                let current = self.current_claude_desktop(app)?;
                self.adopt_claude_desktop_local(app, &current, &desktop_backup, rev)?
            } else {
                let current = self.claude_action_settings(app, payload)?;
                let model = payload.get("model").and_then(Value::as_str);
                self.adopt_claude_code_local(app, &current, model, &code_backup, rev)?
            };
            return Ok((
                json!({
                    "revision":rev + u64::from(changed),
                    "domain":"claude",
                    "client":client,
                    "action":kind,
                    "staged":changed
                }),
                changed,
            ));
        }
        let changed = if client == "claudeDesktop" {
            let Some(remembered) = read_claude_connection(&desktop_backup) else {
                return Ok((
                    json!({"revision":rev,"domain":"claude","client":client,"action":kind,"staged":false}),
                    false,
                ));
            };
            let current = self.current_claude_desktop(app)?;
            let next = leave_claude_desktop(&current, &remembered).map_err(|_| INVALID)?;
            self.stage_claude_desktop_document(app, &current, &next, rev)?
        } else {
            let Some(remembered) = read_claude_connection(&code_backup) else {
                return Ok((
                    json!({"revision":rev,"domain":"claude","client":client,"action":kind,"staged":false}),
                    false,
                ));
            };
            let current = self.claude_action_settings(app, payload)?;
            let next = leave_claude_code(&current, &remembered).map_err(|_| INVALID)?;
            let body = serde_json::to_string_pretty(&next).map_err(|_| INVALID)? + "\n";
            stage_text(app, self, "claude", "settings", "json", &body, rev)?
        };
        Ok((
            json!({
                "revision":rev + u64::from(changed),
                "domain":"claude",
                "client":client,
                "action":kind,
                "staged":changed
            }),
            changed,
        ))
    }
    fn editor(&mut self, app: &App, session: &str, p: &Value, rev: u64) -> Reply {
        let now = std::time::Instant::now();
        self.editors.retain(|_, e| e.expires > now);
        let mut changed = false;
        let id = if let Some(k) = p["editor_token"].as_str() {
            let doc_index = self
                .editors
                .get(k)
                .filter(|e| e.session == session && e.revision == rev)
                .map(|e| e.id.clone())
                .ok_or(CONFLICT)?;
            let d = self.opened.get_mut(&doc_index).ok_or(BAD)?;
            let raw = p["text"].as_str().ok_or(BAD)?;
            let mut text = raw.to_owned();
            let (canonical_domain, canonical_name) = canonical_document(&d.domain, &d.name);
            let desktop_closed = canonical_domain == "claude"
                && canonical_name == "desktop"
                && claude_desktop_paths(app).1.is_none();
            if canonical_domain == "claude"
                && canonical_name == "desktop"
                && let Ok(mut value) = serde_json::from_str::<Value>(&text)
                && value
                    .get("inferenceModels")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            {
                if let Some(object) = value.as_object_mut() {
                    object.remove("inferenceModels");
                    text = serde_json::to_string_pretty(&value).map_err(|_| INVALID)? + "\n";
                }
            }
            if d.domain == "codex"
                && d.name == "config"
                && let (Ok(mut incoming), Some(base)) = (
                    toml::from_str::<toml::Table>(&text),
                    d.base
                        .as_deref()
                        .and_then(|base| toml::from_str::<toml::Table>(base).ok()),
                )
            {
                let managed = crate::activity::codex_home(&app.home).join("model-catalog.json");
                let retired = [
                    crate::activity::codex_home(&app.home).join("young-router-model-catalog.json"),
                    crate::activity::codex_home(&app.home).join("litellm-menu-model-catalog.json"),
                ];
                let base_pointer = base
                    .get("model_catalog_json")
                    .and_then(toml::Value::as_str)
                    .map(PathBuf::from);
                let incoming_pointer = incoming
                    .get("model_catalog_json")
                    .and_then(toml::Value::as_str)
                    .map(PathBuf::from);
                if base_pointer.as_ref() == Some(&managed)
                    && incoming_pointer
                        .as_ref()
                        .is_some_and(|value| retired.contains(value))
                {
                    incoming.insert(
                        "model_catalog_json".into(),
                        managed.to_string_lossy().into_owned().into(),
                    );
                    text = toml::to_string_pretty(&incoming).map_err(|_| INVALID)?;
                }
            }
            if !d.valid(&text) {
                return Err(INVALID);
            }
            if desktop_closed {
                let parsed: Value = serde_json::from_str(&text).map_err(|_| INVALID)?;
                let pending_none = self.claude_desktop_pending.is_none();
                let empty_base =
                    parsed.as_object().is_some_and(|row| row.is_empty()) && d.base.is_none();
                let pending_path = self
                    .claude_desktop_pending
                    .as_ref()
                    .map(|pending| pending.path.clone());
                if pending_none {
                    if empty_base {
                        d.draft = None;
                    } else {
                        self.create_pending_claude_desktop(app, text.clone(), rev)?;
                        self.opened.get_mut(&doc_index).ok_or(BAD)?.path = self
                            .claude_desktop_pending
                            .as_ref()
                            .ok_or(BAD)?
                            .path
                            .clone();
                    }
                } else {
                    d.path = pending_path.ok_or(BAD)?;
                    d.draft = Some(text.clone());
                }
            } else {
                d.draft = (Some(text.as_str()) != d.base.as_deref()).then_some(text);
            }
            changed = true;
            doc_index
        } else {
            let public_domain = p["domain"].as_str().ok_or(BAD)?;
            let public_document = p["document"].as_str().ok_or(BAD)?;
            let (row_domain, row_document) = canonical_document(public_domain, public_document);
            let row = files(&app.home)
                .into_iter()
                .find(|r| {
                    r["domain"] == row_domain.as_str() && r["document"] == row_document.as_str()
                })
                .ok_or(BAD)?;
            let id = row["id"].as_str().ok_or(BAD)?.to_owned();
            if row_domain == "antigravity"
                && row_document == "custom_models"
                && row["exists"] == false
            {
                return Err((
                    "invalid_editor",
                    "The Antigravity model file does not exist",
                ));
            }
            if let Some(document) = self.opened.get_mut(&id) {
                document.domain = public_domain.into();
                document.name = public_document.into();
            } else if row_domain == "claude"
                && row_document == "desktop"
                && claude_desktop_paths(app).1.is_none()
            {
                if self.claude_desktop_pending.is_none() {
                    let display_path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
                    self.opened.insert(
                        id.clone(),
                        Document {
                            domain: public_domain.into(),
                            name: public_document.into(),
                            language: "json".into(),
                            path: display_path,
                            base: None,
                            draft: None,
                            revision: rev,
                        },
                    );
                }
            } else {
                let path = PathBuf::from(row["path"].as_str().ok_or(BAD)?);
                let base = disk(&path)?;
                self.opened.insert(
                    id.clone(),
                    Document {
                        domain: public_domain.into(),
                        name: public_document.into(),
                        language: row["language"].as_str().unwrap().into(),
                        path,
                        base,
                        draft: None,
                        revision: rev,
                    },
                );
            }
            id
        };
        let new_rev = rev + u64::from(changed);
        let d = &self.opened[&id];
        let key = token();
        self.editors.retain(|_, e| {
            if e.revision != rev || (e.session == session && e.id == id) {
                return false;
            }
            if changed && e.session == session && self.opened[&e.id].domain == d.domain {
                e.revision = new_rev;
            }
            e.revision == new_rev
        });
        self.editors.insert(
            key.clone(),
            Editor {
                expires: now + std::time::Duration::from_secs(600),
                session: session.into(),
                id,
                revision: new_rev,
            },
        );
        let base = d.base.as_deref().unwrap_or("");
        Ok((
            json!({"revision":new_rev,"editor_token":key,"domain":d.domain,"document":d.name,"baseline":base,"text":d.draft.as_deref().unwrap_or(base)}),
            changed,
        ))
    }
    pub fn discard_session(&mut self, session: &str) {
        self.editors.retain(|_, editor| editor.session != session);
    }
    fn commit(&mut self, domains: &[&str], m: &str, p: &Value, rev: u64) -> Reply {
        if !p["revision"].is_u64() {
            return Err(CONFLICT);
        }
        let pending = self
            .claude_desktop_pending
            .as_ref()
            .filter(|pending| {
                self.opened.get(&pending.id).is_some_and(|document| {
                    domains.contains(&document.domain.as_str())
                        && (m == "reload" || document.draft.is_some())
                })
            })
            .cloned();
        let desktop = pending.as_ref().and_then(|pending| {
            self.opened
                .get(&pending.id)
                .map(|document| (pending, document))
        });
        if m == "apply"
            && let Some((pending, document)) = desktop
            && (strict_regular_bytes(&pending.meta_path)? != pending.meta_base
                || disk(&pending.path)? != document.base)
        {
            return Err(CONFLICT);
        }
        let docs: Vec<_> = self
            .opened
            .values_mut()
            .filter(|d| {
                domains.contains(&d.domain.as_str()) && (m == "reload" || d.draft.is_some())
            })
            .collect();
        let state = docs
            .iter()
            .map(|d| disk(&d.path))
            .collect::<Result<Vec<_>, _>>()?;
        let n = docs.len();
        if m == "apply" {
            if docs.iter().zip(&state).any(|(d, v)| d.base != *v) {
                return Err(CONFLICT);
            }
            for (i, d) in docs.iter().enumerate() {
                if save(&d.path, d.draft.as_deref().unwrap()).is_err() {
                    for old in docs[..i].iter().rev() {
                        old.restore()?
                    }
                    return Err(IO);
                }
            }
            if let Some(pending) = &pending {
                let meta = serde_json::to_string_pretty(&pending.meta).map_err(|_| INVALID)? + "\n";
                if save(&pending.meta_path, &meta).is_err() {
                    for old in docs.iter().rev() {
                        old.restore()?;
                    }
                    return Err(IO);
                }
            }
        }
        let changed = n > 0;
        let revision = rev + u64::from(changed);
        for (d, v) in docs.into_iter().zip(state) {
            d.base = if m == "apply" { d.draft.take() } else { v };
            d.draft = None;
            d.revision = revision;
        }
        if m == "apply"
            && let Some(pending) = &pending
        {
            self.claude_desktop_pending = None;
            self.claude_meta_baseline = strict_regular_bytes(&pending.meta_path).ok().flatten();
            self.claude_desktop_baseline = strict_regular_bytes(&pending.path).ok().flatten();
            if let Some(document) = self.opened.get_mut(&pending.id) {
                document.path = pending.path.clone();
            }
        }
        if m == "reload" && pending.is_some() {
            self.claude_desktop_pending = None;
        }
        if changed {
            self.editors.clear()
        }
        let reply = if m == "apply" {
            json!({"revision":revision,"applied":true,"status":"applied","completed_operations":n,"pending_operations":0,"issues":[],"domains":domains})
        } else {
            json!({"revision":revision})
        };
        Ok((reply, changed))
    }
    pub fn project(&self, app: &App, m: &str, result: &mut Value, rev: u64) -> Result<(), Failure> {
        if !matches!(m, "snapshot" | "disk_state" | "staged") {
            return Ok(());
        }
        let v = if m == "snapshot" {
            &mut result["snapshot"]
        } else {
            result
        };
        for domain in DOMAINS {
            let mut dirty = false;
            let mut base = rev;
            for d in self.opened.values().filter(|d| d.domain == domain) {
                dirty |= d.draft.is_some();
                base = base.min(d.revision);
            }
            if m != "disk_state" {
                let validation = if domain == "codex" {
                    json!({"valid":self.codex_validation_issues.is_empty(),"issues":self.codex_validation_issues})
                } else if domain == "antigravity" {
                    self.antigravity_validation(app)?
                } else {
                    json!({"valid":true,"issues":[]})
                };
                v["drafts"][domain] = json!({"dirty":dirty,"edited":dirty,"base_revision":base,"validation":validation});
            }
        }
        if m == "snapshot" {
            v["domains"]["codex"] = self.codex_client_state(app, rev);
            v["domains"]["claude"] = self.claude_client_state(app, rev);
            v["domains"]["clients"] = json!({"domain": "clients", "revision": rev.max(1)});
        }
        if m != "disk_state" {
            let dirty = self.dirty("claude");
            v["drafts"]["claude"]["dirty"] = json!(dirty);
            v["drafts"]["claude"]["edited"] = json!(dirty);
        }
        Ok(())
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn claude_endpoint_matches_its_root_with_or_without_v1_on_either_side() {
        assert!(local_claude_endpoint(
            "http://127.0.0.1:12390/v1",
            "http://127.0.0.1:12390"
        ));
        assert!(local_claude_endpoint(
            "http://127.0.0.1:12390",
            "http://127.0.0.1:12390/v1"
        ));
        assert!(local_claude_endpoint(
            "http://127.0.0.1:12390/v1/",
            "http://127.0.0.1:12390"
        ));
        assert!(local_claude_endpoint(
            "HTTP://127.0.0.1:12390/V1",
            "http://127.0.0.1:12390"
        ));
        assert!(!local_claude_endpoint(
            "http://127.0.0.1:12391",
            "http://127.0.0.1:12390"
        ));
        assert!(!local_claude_endpoint(
            "http://127.0.0.1:12390/v1x",
            "http://127.0.0.1:12390"
        ));
        assert!(!local_claude_endpoint("", "http://127.0.0.1:12390"));
    }

    #[test]
    fn legacy_codex_token_budget_is_removed_once_and_later_user_value_survives() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_config = dir.path().join("config.yaml");
        let codex_home = dir.path().join("codex-home");
        let first = codex_remove_legacy_forced_token_budget(
            "[features]\ntoken_budget = true\ngoals = true\n",
            &runtime_config,
            &codex_home,
        );
        let first: toml::Table = toml::from_str(&first).unwrap();
        assert!(first["features"].get("token_budget").is_none());
        assert_eq!(first["features"]["goals"].as_bool(), Some(true));

        let second = codex_remove_legacy_forced_token_budget(
            "[features]\ntoken_budget = true\ngoals = true\n",
            &runtime_config,
            &codex_home,
        );
        let second: toml::Table = toml::from_str(&second).unwrap();
        assert_eq!(second["features"]["token_budget"].as_bool(), Some(true));
    }

    #[test]
    fn codex_snapshot_projects_feature_switches_and_provider_search() {
        let config: toml::Table = toml::from_str(
            r#"
model_provider = "local"

[model_providers.local]
supports_standalone_web_search = true

[features]
web_search_use = true
image_generation_use = false
computer_use = true
future_use = "not-a-switch"
other = true
"#,
        )
        .unwrap();
        assert!(codex_standalone_search_enabled(&config));
        let features = codex_snapshot_features(&config);
        assert_eq!(features["computer_use"], true);
        assert!(features["web_search"].is_null());
        assert!(features["image_generation"].is_null());
        assert!(features["future_use"].is_null());
        assert_eq!(features["web_search_use"], true);
        assert_eq!(features["image_generation_use"], false);
        assert_eq!(features.as_object().unwrap().len(), 32);
        assert!(features.get("other").is_none());
    }

    #[test]
    fn codex_search_requires_the_explicit_active_provider() {
        let implicit: toml::Table =
            toml::from_str("[model_providers.openai]\nsupports_standalone_web_search = true\n")
                .unwrap();
        assert!(!codex_standalone_search_enabled(&implicit));
        let disabled: toml::Table = toml::from_str(
            r#"
model_provider = "local"
[model_providers.local]
supports_standalone_web_search = false
"#,
        )
        .unwrap();
        assert!(!codex_standalone_search_enabled(&disabled));
    }

    #[test]
    fn installed_codex_surfaces_become_feature_switch_keys() {
        assert_eq!(
            surface_feature_keys_from_mcp(&json!({
                "mcpServers": {"cua_repl": {"env": {
                    "CUA_REPL_ENABLED_SURFACES": "image_generation, web_search,image_generation,"
                }}}
            })),
            Some(vec![
                "image_generation_use".to_owned(),
                "image_generation_use".to_owned(),
                "web_search_use".to_owned(),
            ])
        );
        assert_eq!(surface_feature_keys_from_mcp(&json!({})), None);
    }

    #[test]
    fn image_context_mcp_registration_accepts_new_and_legacy_ids() {
        assert!(image_context_mcp_registered(&json!({
            "mcp_servers": {"image_context": {"command": "/opt/rust"}}
        })));
        assert!(image_context_mcp_registered(&json!({
            "mcp_servers": [{"id":"young_router_image_context","command":"/old/python"}]
        })));
        assert!(!image_context_mcp_registered(&json!({
            "mcp_servers": {"image_context": {"command": "  "}}
        })));
    }

    #[test]
    fn image_context_mcp_patch_preserves_other_servers_and_migrates_legacy() {
        let mut config: toml::Table = toml::from_str(
            "[mcp_servers.other]\ncommand = \"/usr/bin/other\"\n\n[mcp_servers.young_router_image_context]\ncommand = \"/old\"\n",
        )
        .unwrap();
        assert!(apply_image_context_mcp_patch(
            &mut config,
            true,
            "/app/young-router",
            &["image-context-mcp".into()],
            ""
        ));
        let servers = config["mcp_servers"].as_table().unwrap();
        assert!(!servers.contains_key("young_router_image_context"));
        assert_eq!(servers["other"]["command"].as_str(), Some("/usr/bin/other"));
        let entry = servers["image_context"].as_table().unwrap();
        assert_eq!(entry["command"].as_str(), Some("/app/young-router"));
        assert_eq!(entry["transport"].as_str(), Some("stdio"));
        assert_eq!(entry["required"].as_bool(), Some(false));

        assert!(apply_image_context_mcp_patch(
            &mut config,
            false,
            "",
            &[],
            ""
        ));
        let servers = config["mcp_servers"].as_table().unwrap();
        assert!(!servers.contains_key("image_context"));
        assert!(servers.contains_key("other"));
    }

    #[test]
    fn codex_structured_snapshot_projects_permissions_agents_skills_and_advanced() {
        let config: toml::Table = toml::from_str(
            r#"
file_opener = "cursor"
approval_policy = { granular = { sandbox_approval = true } }
approvals_reviewer = "guardian_subagent"
default_permissions = ":workspace"
sandbox_mode = "workspace-write"
mcp_oauth_credentials_store = "keyring"

[sandbox_workspace_write]
network_access = true
writable_roots = ["/tmp", "/var"]

[agents]
max_threads = 4
max_depth = 2
custom_agent = "preserved"

[skills]
zeta = {}
alpha = {}

[shell_environment_policy]
inherit = "core"

[history]
persistence = "save-all"
"#,
        )
        .unwrap();
        let snapshot_auth = json!({"OPENAI_API_KEY":"snapshot-secret-marker"});
        let structured = codex_structured_snapshot(&config, json!({}), &snapshot_auth);
        assert_eq!(structured["api_key"], "configured");
        assert!(!structured.to_string().contains("snapshot-secret-marker"));
        assert_eq!(
            structured["permissions"],
            json!({
                "mode": "mixed",
                "sandbox_mode": "workspace-write",
                "approval_policy": {"granular": {"sandbox_approval": true}},
                "approvals_reviewer": "guardian_subagent",
                "default_permissions": ":workspace",
                "network_access": true,
                "writable_roots": ["/tmp", "/var"],
            })
        );
        assert_eq!(
            structured["agents"],
            json!({
                "max_threads": 4,
                "max_depth": 2,
                "custom_agent": "preserved",
            })
        );
        assert_eq!(structured["skills"], json!(["alpha", "zeta"]));
        assert_eq!(
            structured["advanced"],
            json!({
                "shell_environment_inherit": "core",
                "history_persistence": "save-all",
                "agents_max_threads": "4",
                "agents_max_depth": "2",
                "mcp_oauth_credentials_store": "configured",
            })
        );
        assert_eq!(structured["file_opener"], "cursor");

        let mut profile = config.clone();
        profile.remove("sandbox_mode");
        profile.remove("sandbox_workspace_write");
        assert_eq!(
            codex_structured_snapshot(&profile, json!({}), &json!({}))["permissions"]["mode"],
            "profile"
        );
        let mut legacy = profile.clone();
        legacy.remove("default_permissions");
        legacy.insert("sandbox_mode".into(), "read-only".into());
        assert_eq!(
            codex_structured_snapshot(&legacy, json!({}), &json!({}))["permissions"]["mode"],
            "legacy"
        );
        legacy.remove("sandbox_mode");
        assert_eq!(
            codex_structured_snapshot(&legacy, json!({}), &json!({}))["permissions"]["mode"],
            "unset"
        );
    }

    #[test]
    fn codex_structured_snapshot_redacts_urls_commands_env_and_reports_transport() {
        let config: toml::Table = toml::from_str(
            r#"
openai_base_url = "https://openai.example.test/v1?token=openai-secret&mode=normal"
model_provider = "custom"

[model_providers.custom]
base_url = "https://provider.example.test/v1?api_key=provider-secret&mode=normal"
model_catalog_url = "https://catalog.example.test/models?auth=catalog-secret&x=1"
wire_api = "responses"

[mcp_servers."empty"]
command = ""
url = ""

[mcp_servers."stdio"]
command = "tool --token=command-secret sk-command-secret-123"
url = ""
env = { OPENAI_API_KEY = "env-secret", NORMAL = "safe-value", CALLBACK = "https://env.example.test/x?token=env-query-secret&ok=1" }

[mcp_servers."http"]
command = ""
url = "https://mcp.example.test/run?key=mcp-secret&safe=yes"

[mcp_servers."invalid"]
command = "run"
url = "https://mcp.example.test/run"
"#,
        )
        .unwrap();
        let auth = json!({"OPENAI_API_KEY": "snapshot-auth-secret", "other": "keep"});
        let snapshot = codex_structured_snapshot(&config, json!({}), &auth);
        let serialized = snapshot.to_string();
        for secret in [
            "snapshot-auth-secret",
            "openai-secret",
            "provider-secret",
            "catalog-secret",
            "command-secret",
            "env-secret",
            "env-query-secret",
            "mcp-secret",
        ] {
            assert!(!serialized.contains(secret), "{secret}: {snapshot}");
        }
        assert_eq!(snapshot["api_key"], "configured");
        assert_eq!(
            snapshot["openai_base_url"],
            "https://openai.example.test/v1?token=configured&mode=normal"
        );
        let provider = snapshot["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "custom")
            .unwrap();
        assert_eq!(
            provider["base_url"],
            "https://provider.example.test/v1?api_key=configured&mode=normal"
        );
        assert_eq!(
            provider["model_catalog_url"],
            "https://catalog.example.test/models?auth=configured&x=1"
        );
        let server = |id: &str| {
            snapshot["mcp_servers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .unwrap()
        };
        assert_eq!(server("empty")["transport"], "unknown");
        assert_eq!(server("stdio")["transport"], "stdio");
        assert_eq!(server("http")["transport"], "http");
        assert_eq!(server("invalid")["transport"], "invalid");
        assert_eq!(
            server("stdio")["command"],
            "tool --token=configured configured"
        );
        assert_eq!(server("stdio")["env"]["OPENAI_API_KEY"], "configured");
        assert_eq!(server("stdio")["env"]["NORMAL"], "safe-value");
        assert_eq!(
            server("stdio")["env"]["CALLBACK"],
            "https://env.example.test/x?token=configured&ok=1"
        );
        assert_eq!(
            server("http")["url"],
            "https://mcp.example.test/run?key=configured&safe=yes"
        );
        assert_eq!(
            codex_structured_snapshot(&config, json!({}), &json!({}))["api_key"],
            ""
        );
    }

    #[test]
    fn codex_snapshot_and_validation_follow_python_truthiness_and_scalar_shapes() {
        let config: toml::Table = toml::from_str(
            r#"
model = true
model_context_window = true
model_auto_compact_token_limit = false
model_provider = "custom"

[model_providers.custom]
wire_api = ""
experimental_bearer_token = 1

[mcp_servers.integer-command]
command = 0
url = ["present"]

[mcp_servers.status-command]
command = ""
url = 0
"#,
        )
        .unwrap();
        let structured = codex_structured_snapshot(&config, json!({}), &json!({}));
        assert_eq!(structured["model_context_window"], "True");
        assert_eq!(structured["model_auto_compact_token_limit"], "False");
        assert_eq!(structured["providers"][0]["wire_api"], "responses");
        assert_eq!(structured["providers"][0]["auth_mode"], "bearer");
        assert_eq!(structured["mcp_servers"][0]["transport"], "http");
        assert_eq!(structured["mcp_servers"][1]["transport"], "unknown");
        assert_eq!(Documents::codex_direct_api_model(&config), true);

        let auth = json!({"OPENAI_API_KEY": "snapshot-key"});
        assert_eq!(
            codex_effective_key(&config, &auth),
            (String::new(), "bearer")
        );
        let without_auth: toml::Table =
            toml::from_str("model_provider = \"custom\"\n[model_providers.custom]\nname = \"x\"\n")
                .unwrap();
        assert_eq!(
            codex_effective_key(&without_auth, &auth),
            (String::new(), "none")
        );

        let conflict: toml::Table = toml::from_str(
            "[model_providers.custom]\nenv_key = 1\nexperimental_bearer_token = \"key\"\n",
        )
        .unwrap();
        assert!(!support::codex_config_valid(&conflict));
        let empty_truthy: toml::Table =
            toml::from_str("[mcp_servers.server]\ncommand = 0\nurl = []\n").unwrap();
        assert!(support::codex_config_valid(&empty_truthy));
    }

    #[test]
    fn codex_permissions_patch_switches_modes_and_validates_scoped_fields() {
        let mut text = r#"
sandbox_mode = "workspace-write"
approval_policy = "on-request"

[sandbox_workspace_write]
network_access = false
writable_roots = ["/old"]
"#
        .to_owned();
        text = codex_text_apply_permissions_patch(&text, &json!({"mode": "profile"})).unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(config["default_permissions"].as_str(), Some(":workspace"));
        assert!(config.get("sandbox_mode").is_none());
        assert!(config.get("sandbox_workspace_write").is_none());

        text = codex_text_apply_permissions_patch(
            &text,
            &json!({"mode":"profile","default_permissions":":custom"}),
        )
        .unwrap();
        assert_eq!(
            toml::from_str::<toml::Table>(&text).unwrap()["default_permissions"].as_str(),
            Some(":custom")
        );

        text = codex_text_apply_permissions_patch(&text, &json!({"mode":"legacy"})).unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(config["sandbox_mode"].as_str(), Some("workspace-write"));
        assert!(config.get("default_permissions").is_none());

        text = codex_text_apply_permissions_patch(
            &text,
            &json!({
                "mode":"legacy",
                "sandbox_mode":"read-only",
                "approval_policy":{"granular":{"rules":true}},
                "approvals_reviewer":"user",
                "network_access":true,
                "writable_roots":["/tmp"]
            }),
        )
        .unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(config["sandbox_mode"].as_str(), Some("read-only"));
        assert_eq!(config["approvals_reviewer"].as_str(), Some("user"));
        assert_eq!(
            config["approval_policy"]["granular"]["rules"].as_bool(),
            Some(true)
        );
        assert_eq!(
            config["sandbox_workspace_write"]["network_access"].as_bool(),
            Some(true)
        );
        assert_eq!(
            config["sandbox_workspace_write"]["writable_roots"]
                .as_array()
                .unwrap(),
            &[toml::Value::String("/tmp".into())]
        );

        let ignored = codex_text_apply_permissions_patch(
            &text,
            &json!({
                "mode":"profile",
                "sandbox_mode":"not-a-mode",
                "network_access":"not-a-bool",
                "writable_roots":[""]
            }),
        )
        .unwrap();
        assert!(
            toml::from_str::<toml::Table>(&ignored)
                .unwrap()
                .get("sandbox_workspace_write")
                .is_none()
        );

        text = codex_text_apply_permissions_patch(
            &text,
            &json!({"mode":"unset","approval_policy":null,"approvals_reviewer":null}),
        )
        .unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert!(config.get("sandbox_mode").is_none());
        assert!(config.get("sandbox_workspace_write").is_none());
        assert!(config.get("default_permissions").is_none());
        assert!(config.get("approval_policy").is_none());
        assert!(config.get("approvals_reviewer").is_none());

        for patch in [
            json!({"mode": "other"}),
            json!({"approval_policy": true}),
            json!({"approvals_reviewer": "line\nbreak"}),
            json!({"sandbox_mode": "other"}),
            json!({"network_access": "yes"}),
            json!({"writable_roots": ["/tmp", ""]}),
        ] {
            assert_eq!(
                codex_text_apply_permissions_patch(&text, &patch),
                Err(CODEX_PATCH_INVALID),
                "{patch}"
            );
        }
    }

    #[test]
    fn codex_inline_sandbox_edits_are_refused_without_losing_raw_text() {
        let raw = r#"# keep this comment
sandbox_workspace_write = { network_access = false, custom = "keep" }
"#;
        assert_eq!(
            codex_text_apply_permissions_patch(raw, &json!({"network_access": true})),
            Err(CODEX_INLINE_SANDBOX)
        );
        assert_eq!(
            codex_text_apply_permissions_patch(raw, &json!({"network_access": null})),
            Err(CODEX_INLINE_SANDBOX)
        );
        let switched = codex_text_apply_permissions_patch(raw, &json!({"mode":"profile"})).unwrap();
        assert!(switched.starts_with("# keep this comment\n"));
        assert!(!switched.contains("sandbox_workspace_write"));
        assert!(switched.contains("default_permissions = \":workspace\""));
    }

    #[test]
    fn codex_text_patch_preserves_unrelated_formatting_and_new_tables() {
        let raw = r#"# heading
model = "old"
unknown_setting = "keep"

[features]
  goals = false  # rewritten value
# untouched feature comment
remote_future_feature = true

# untouched agent block
[agents]
max_threads = 2
unknown_agent = "keep"

[history]
persistence = "none"
"#;
        let mut text = crate::codex_toml::set_top_level_value(
            raw,
            "model",
            &toml::Value::String("new".into()),
        )
        .unwrap();
        text = codex_text_apply_features_patch(&text, &json!({"goals": true, "future_use": true}))
            .unwrap();
        text = codex_text_apply_agents_patch(
            &text,
            &json!({"max_threads": 8, "max_depth": 3, "interrupt_message": true}),
        )
        .unwrap();
        text = codex_text_apply_enabled_entries_patch(
            &text,
            "plugins",
            &json!([{"id":"new-plugin","enabled":true}]),
        )
        .unwrap();
        text = codex_text_apply_mcp_patch(
            &text,
            &json!([{
                "id":"new-server",
                "command":"server --token=secret",
                "env":{"NORMAL":"one","OPENAI_API_KEY":"secret"},
                "args":["--one"],
                "transport":"stdio"
            }]),
        )
        .unwrap();
        assert!(text.starts_with("# heading\nmodel = \"new\"\nunknown_setting = \"keep\""));
        assert!(text.contains("  goals = true\n# untouched feature comment"));
        assert!(text.contains("# untouched feature comment\nremote_future_feature = true"));
        assert!(text.contains("# untouched agent block\nfuture_use = true\n[agents]\nmax_threads = 8\nunknown_agent = \"keep\"\n\nmax_depth = 3\ninterrupt_message = true\n[history]"));
        assert!(text.contains("[plugins.new-plugin]\nenabled = true"));
        assert!(text.contains("[mcp_servers.new-server]"));
        assert!(text.contains("env = { NORMAL = \"one\", OPENAI_API_KEY = \"secret\" }"));
        assert!(text.contains("[history]\npersistence = \"none\"\n"));
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(parsed["features"]["future_use"].as_bool(), Some(true));
        assert_eq!(parsed["agents"]["max_depth"].as_integer(), Some(3));
        assert_eq!(
            parsed["plugins"]["new-plugin"]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(
            parsed["mcp_servers"]["new-server"]["command"].as_str(),
            Some("server --token=secret")
        );

        let removed = crate::codex_toml::remove_table(&text, &["agents"]);
        assert!(!removed.contains("[agents]"));
        assert!(removed.contains("[history]\npersistence = \"none\"\n"));
        assert_eq!(
            codex_text_apply_features_patch(&text, &json!({"goals": "yes"})),
            Err(CODEX_PATCH_INVALID)
        );
        assert_eq!(
            codex_text_apply_features_patch(
                "features = { goals = true }\n",
                &json!({"goals": false})
            ),
            Err(CODEX_INLINE_FEATURES)
        );
    }

    #[test]
    fn codex_agents_and_advanced_patches_enforce_types_and_removal() {
        let mut text = r#"
file_opener = "cursor"
mcp_oauth_credentials_store = "auto"

[agents]
max_threads = 2
max_depth = 1
job_max_runtime_seconds = 30
interrupt_message = false
unknown = "keep"

[shell_environment_policy]
inherit = "all"
unrelated = "keep"

[history]
persistence = "none"
unrelated = 7
"#
        .to_owned();
        text = codex_text_apply_agents_patch(
            &text,
            &json!({
                "max_threads":4,
                "max_depth":null,
                "job_max_runtime_seconds":null,
                "interrupt_message":true
            }),
        )
        .unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(config["agents"]["max_threads"].as_integer(), Some(4));
        assert_eq!(config["agents"]["interrupt_message"].as_bool(), Some(true));
        assert_eq!(config["agents"]["unknown"].as_str(), Some("keep"));
        assert!(config["agents"].get("max_depth").is_none());
        assert!(config["agents"].get("job_max_runtime_seconds").is_none());

        for patch in [
            json!({"unknown": 1}),
            json!({"max_threads": 0}),
            json!({"max_threads": true}),
            json!({"interrupt_message": 1}),
        ] {
            assert_eq!(
                codex_text_apply_agents_patch(&text, &patch),
                Err(CODEX_PATCH_INVALID),
                "{patch}"
            );
        }

        text = codex_text_apply_advanced_patch(
            &text,
            &json!({
                "shell_environment_inherit":"core",
                "history_persistence":"save-all",
                "agents_max_threads":" 8 ",
                "agents_max_depth":3,
                "file_opener":"vscode",
                "mcp_oauth_credentials_store":"keyring"
            }),
            false,
        )
        .unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(
            config["shell_environment_policy"]["inherit"].as_str(),
            Some("core")
        );
        assert_eq!(config["history"]["persistence"].as_str(), Some("save-all"));
        assert_eq!(config["agents"]["max_threads"].as_integer(), Some(8));
        assert_eq!(config["agents"]["max_depth"].as_integer(), Some(3));
        assert_eq!(config["file_opener"].as_str(), Some("vscode"));
        assert_eq!(
            config["mcp_oauth_credentials_store"].as_str(),
            Some("keyring")
        );

        let protected =
            codex_text_apply_advanced_patch(&text, &json!({"file_opener":"windsurf"}), true)
                .unwrap();
        assert_eq!(
            toml::from_str::<toml::Table>(&protected).unwrap()["file_opener"].as_str(),
            Some("vscode")
        );

        text = codex_text_apply_advanced_patch(
            &text,
            &json!({
                "shell_environment_inherit":null,
                "history_persistence":null,
                "agents_max_threads":"",
                "agents_max_depth":null,
                "file_opener":null,
                "mcp_oauth_credentials_store":null
            }),
            false,
        )
        .unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert!(config["shell_environment_policy"].get("inherit").is_none());
        assert_eq!(
            config["shell_environment_policy"]["unrelated"].as_str(),
            Some("keep")
        );
        assert_eq!(config["history"]["unrelated"].as_integer(), Some(7));
        assert!(config.get("file_opener").is_none());
        assert!(config.get("mcp_oauth_credentials_store").is_none());
        assert!(config["agents"].get("max_threads").is_none());
        assert!(config["agents"].get("max_depth").is_none());

        for patch in [
            json!({"unknown": true}),
            json!({"shell_environment_inherit": "inherit"}),
            json!({"history_persistence": "always"}),
            json!({"agents_max_threads": "   "}),
            json!({"agents_max_depth": 0}),
            json!({"file_opener": "emacs"}),
            json!({"mcp_oauth_credentials_store": "memory"}),
        ] {
            assert_eq!(
                codex_text_apply_advanced_patch(&text, &patch, false),
                Err(CODEX_PATCH_INVALID),
                "{patch}"
            );
        }
    }

    #[test]
    fn claude_snapshot_reads_env_and_permission_gates() {
        assert_eq!(claude_surface_snapshot(&json!({})), (false, true, true));
        assert_eq!(
            claude_surface_snapshot(&json!({
                "env": {
                    "CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK": "on",
                    "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "TRUE"
                },
                "permissions": {"disableAutoMode": "disable"}
            })),
            (true, false, false)
        );
        assert_eq!(
            claude_surface_snapshot(&json!({
                "disableAutoMode": "disable",
                "autoMemoryEnabled": false
            })),
            (false, false, false)
        );
    }
}
