use crate::wire::Wire;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU8, Ordering},
    },
    time::Instant,
};

pub struct Config {
    pub cursors: Mutex<std::collections::HashMap<String, usize>>,
    pub key: String,
    pub routes: Vec<Route>,
    pub doc: Value,
    pub(crate) provider_metadata_normalized: bool,
    /// The in-process `litellm.model_cost` equivalent: the local cost map's
    /// explicit non-streaming entries plus this document's registered routes.
    pub model_cost: serde_json::Map<String, Value>,
    pub runtime_config: Option<PathBuf>,
    media_bases: std::collections::HashMap<String, (bool, bool, bool)>,
    media_cache_version: std::sync::atomic::AtomicU64,
}
pub struct Route {
    pub id: String,
    pub name: String,
    pub stored_model: String,
    pub custom_provider: String,
    pub upstream: String,
    pub gate_model: String,
    pub base: String,
    /// The managed account integration this route's configured base names,
    /// when there is one.  Provider catalog statements belong to the account
    /// that published them, so route-level reasoning lookups key on this id.
    pub managed_provider: Option<String>,
    pub key: String,
    pub order: f64,
    /// Effective deployment order used by retry target constraints.
    ///
    /// This follows the original `_deployment_order` coercion exactly, where
    /// a missing or blank order is the default order 1 and `litellm_params`
    /// takes precedence over `model_info`.
    pub retry_order: Option<f64>,
    pub context: Option<u64>,
    pub info: Value,
    pub(crate) model_mode: Option<ModelMode>,
    pub wire: Wire,
    pub fixed: bool,
    pub(crate) media: AtomicU8,
    pub audio: bool,
    pub slots: Arc<crate::concurrency::Slots>,
    pub state: Mutex<Health>,
    pub search_rejected_at: Arc<Mutex<Option<Instant>>>,
    pub native_gemini: bool,
}

impl Route {
    pub(crate) fn realtime(&self) -> bool {
        self.model_mode == Some(ModelMode::Realtime)
    }

    pub fn image(&self) -> bool {
        self.media.load(Ordering::Relaxed) & 1 != 0
    }

    pub fn video(&self) -> bool {
        self.media.load(Ordering::Relaxed) & 2 != 0
    }

    /// The model name probes and search send after dropping the first stored
    /// LiteLLM segment, matching the original `_wire_model_name` helpers.
    pub fn probe_model(&self) -> &str {
        probe_model_name(&self.stored_model)
    }

    /// The upstream id shown in provider and catalog metadata. Only the
    /// transport prefixes this app owns are presentation syntax.
    pub fn display_model(&self) -> &str {
        display_upstream_model_name(&self.stored_model)
    }

    /// The model sent for one client-to-upstream wire selection.
    ///
    /// A native Messages call strips only the transport prefix LiteLLM owns.
    /// Chat and Responses calls, including one converted to Messages by a fixed
    /// Anthropic surface, additionally consume the `responses/` adapter segment
    /// carried by canonical `openai/responses/<model>` routes.
    pub fn upstream_model_for(&self, client_wire: Wire, wire: Wire) -> &str {
        if wire == Wire::Messages && client_wire == Wire::Messages {
            self.display_model()
        } else {
            &self.upstream
        }
    }

    /// LiteLLM treats `openai/responses/<model>` as Responses API syntax even
    /// when the route's declared fallback surface is Chat.
    pub fn forces_responses_wire(&self) -> bool {
        self.stored_model.starts_with("openai/responses/")
    }
}

pub(crate) fn normalized_model_name(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len() + 4);
    let mut previous = false;
    for character in value.chars() {
        if matches!(character, '_' | '.' | ':') {
            if !normalized.ends_with('-') {
                normalized.push('-');
            }
            previous = false;
            continue;
        }
        if character.is_ascii_uppercase() && previous && !normalized.ends_with('-') {
            normalized.push('-');
        }
        normalized.push(character.to_ascii_lowercase());
        previous = character.is_ascii_lowercase() || character.is_ascii_digit();
    }
    normalized
}

#[derive(Default)]
pub struct Health {
    pub thinking: crate::thinking::Memory,
    pub failed: u32,
    pub until: Option<Instant>,
    pub network_failure: bool,
    pub cooldown_key: Option<String>,
    pub cooldown_scope: Option<String>,
    pub learned: Option<(Wire, Instant)>,
    pub fingerprint_until: Option<Instant>,
    pub shared_state: Option<PathBuf>,
}

const UPSTREAM_MODEL_PREFIXES: &[&str] = &[
    "openai",
    "anthropic",
    "chatgpt",
    "ai21",
    "aleph_alpha",
    "anyscale",
    "azure",
    "baichuan",
    "baseten",
    "bedrock",
    "cerebras",
    "clarifai",
    "cloudflare",
    "cohere",
    "codestral",
    "dashscope",
    "databricks",
    "deepinfra",
    "deepseek",
    "fireworks_ai",
    "gemini",
    "github",
    "groq",
    "huggingface",
    "hyperbolic",
    "lambda_ai",
    "lm_studio",
    "minimax",
    "mistral",
    "moonshot",
    "nebius",
    "nlp_cloud",
    "novita",
    "nvidia_nim",
    "ollama",
    "ollama_chat",
    "openrouter",
    "palm",
    "perplexity",
    "petals",
    "predibase",
    "qwen",
    "replicate",
    "sagemaker",
    "sambanova",
    "together_ai",
    "triton",
    "vertex_ai",
    "vertex_ai_beta",
    "vllm",
    "volcengine",
    "voyage",
    "watsonx",
    "xai",
    "zhipuai",
];

pub(crate) fn is_upstream_model_prefix(value: &str) -> bool {
    UPSTREAM_MODEL_PREFIXES.contains(&value)
}

pub(crate) const DEFAULT_MASTER_KEY: &str = "sk-young-router";

fn display_upstream_model_name(model: &str) -> &str {
    let model = model.trim();
    match model.split_once('/') {
        Some(("openai" | "anthropic" | "chatgpt", rest)) => rest.trim(),
        _ => model,
    }
}

fn probe_model_name(model: &str) -> &str {
    let model = model.trim();
    match model.split_once('/') {
        Some((_, rest)) => rest.trim(),
        None => model,
    }
}

fn direct_upstream_model(model: &str) -> &str {
    let model = model.trim();
    if let Some(rest) = model.strip_prefix("openai/responses/") {
        return rest.trim();
    }
    display_upstream_model_name(model)
}

fn managed_account_gate_model(model: &str) -> String {
    display_upstream_model_name(model).to_owned()
}

fn forces_responses_wire(model: &str) -> bool {
    model.trim().starts_with("openai/responses/")
}

pub fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default().trim()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModelMode {
    Chat,
    Embedding,
    Image,
    Video,
    Audio,
    Realtime,
}

impl ModelMode {
    pub(crate) fn declared(info: &Value, params: &Value) -> Option<Self> {
        Self::parse(text(&info["mode"]))
            .or_else(|| Self::parse(text(&params["mode"])))
            .or_else(|| {
                let (image, video, audio) = crate::model_contexts::declared_generation_kind(info);
                if video {
                    Some(Self::Video)
                } else if audio {
                    Some(Self::Audio)
                } else if image {
                    Some(Self::Image)
                } else {
                    None
                }
            })
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "chat" | "completion" | "responses" => Some(Self::Chat),
            "embedding" | "embeddings" => Some(Self::Embedding),
            "image_generation" | "image_edit" => Some(Self::Image),
            "video_generation" => Some(Self::Video),
            "audio_generation" | "audio_speech" | "audio_transcription" => Some(Self::Audio),
            "realtime" => Some(Self::Realtime),
            _ => None,
        }
    }

    pub(crate) fn mode(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Embedding => "embedding",
            Self::Image => "image_generation",
            Self::Video => "video_generation",
            Self::Audio => "audio_generation",
            Self::Realtime => "realtime",
        }
    }

    pub(crate) fn media_kind(self) -> (bool, bool, bool) {
        match self {
            Self::Image => (true, false, false),
            Self::Video => (true, true, false),
            Self::Audio => (false, false, true),
            Self::Chat | Self::Embedding | Self::Realtime => (false, false, false),
        }
    }
}

pub fn token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}
fn check_save_target(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(!metadata.is_symlink(), "refusing symlink target");
            ensure!(metadata.is_file(), "refusing non-regular target");
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub fn save(path: &Path, data: &str) -> Result<()> {
    check_save_target(path)?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    crate::runtime_store::create_private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(data.as_bytes())?;
    tmp.as_file().sync_all()?;
    check_save_target(path)?;
    tmp.persist(path)?;
    // Some filesystems do not support syncing a directory after rename.
    let _ = fs::File::open(dir).and_then(|parent| parent.sync_all());
    Ok(())
}

const PROVIDER_AUTH_KEY: &str = "x-young-router-provider-auth";
const WORKBUDDY_AI_BASE: &str = "os.environ/YOUNG_ROUTER_WORKBUDDY_AI_BASE";
const WORKBUDDY_AI_KEY: &str = "os.environ/YOUNG_ROUTER_WORKBUDDY_AI_KEY";
const WORKBUDDY_GLOBAL_BASE: &str = "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE";
const WORKBUDDY_GLOBAL_KEY: &str = "os.environ/YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY";

fn canonical_provider_auth_kind(stored: &str) -> Option<&'static str> {
    Some(match stored {
        "api_key" => "api_key",
        "openai_login" => "openai_login",
        "workbuddy_login" | "workbuddy" => "workbuddy_login",
        "workbuddy_global_login" | "workbuddy_ai_login" | "workbuddy-global" => {
            "workbuddy_global_login"
        }
        "our_free_model_login"
        | "opencode2dsh_login"
        | "our_free_model"
        | "our-free-model"
        | "our_free_model_kilo"
        | "our-free-model-kilo"
        | "kilo_login" => "our_free_model_login",
        "claude_login" => "api_key",
        _ => return None,
    })
}

fn canonical_managed_reference(value: &str) -> Option<&'static str> {
    match value.trim() {
        WORKBUDDY_AI_BASE => Some(WORKBUDDY_GLOBAL_BASE),
        WORKBUDDY_AI_KEY => Some(WORKBUDDY_GLOBAL_KEY),
        _ => None,
    }
}

fn normalize_managed_reference(value: &mut Value) -> bool {
    let Some(canonical) = value.as_str().and_then(canonical_managed_reference) else {
        return false;
    };
    *value = Value::String(canonical.to_owned());
    true
}

enum ProviderAuthNormalization {
    Unchanged,
    Changed,
    Remove,
}

fn normalize_provider_auth(provider: &mut Value) -> Result<ProviderAuthNormalization> {
    let Some(auth) = provider.get_mut(PROVIDER_AUTH_KEY) else {
        return Ok(ProviderAuthNormalization::Unchanged);
    };
    if auth.is_null() {
        return Ok(ProviderAuthNormalization::Unchanged);
    }
    let object = auth
        .as_object_mut()
        .context("Provider authentication is invalid")?;
    ensure!(
        object
            .keys()
            .all(|key| matches!(key.as_str(), "kind" | "credential_ref")),
        "Provider authentication is invalid"
    );
    let stored = match object.get("kind") {
        None => "api_key".to_owned(),
        Some(Value::String(kind)) => kind.clone(),
        Some(_) => bail!("Provider authentication is invalid"),
    };
    let kind = canonical_provider_auth_kind(&stored)
        .ok_or_else(|| anyhow::anyhow!("Provider authentication is invalid"))?;
    let credential_ref = match object.get("credential_ref") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(reference)) => {
            let reference = reference.trim();
            ensure!(
                reference.len() <= 256 && !reference.contains(['\0', '\r', '\n']),
                "Provider credential reference is invalid"
            );
            reference.to_owned()
        }
        Some(_) => String::new(),
    };
    if kind == "api_key" {
        ensure!(
            credential_ref.is_empty() || kind != stored.as_str(),
            "API key authentication cannot reference a login credential"
        );
        return Ok(if stored == "claude_login" {
            ProviderAuthNormalization::Remove
        } else {
            ProviderAuthNormalization::Unchanged
        });
    }
    let mut changed = false;
    if stored != kind {
        object.insert("kind".into(), Value::String(kind.to_owned()));
        changed = true;
    }
    if let Some(Value::String(reference)) = object.get("credential_ref") {
        let trimmed = reference.trim().to_owned();
        if trimmed != *reference {
            object.insert("credential_ref".into(), Value::String(trimmed.clone()));
            changed = true;
        }
        if trimmed.is_empty() && stored != kind {
            object.remove("credential_ref");
        }
    } else if credential_ref.is_empty() && stored != kind {
        object.remove("credential_ref");
    }
    Ok(if changed {
        ProviderAuthNormalization::Changed
    } else {
        ProviderAuthNormalization::Unchanged
    })
}

pub(crate) fn migrate_model_descriptions(models: &mut [Value]) -> bool {
    let mut changed = false;
    for model in models {
        if let Some(info) = model.get_mut("model_info").and_then(Value::as_object_mut)
            && let Some(description) = info.remove("x-young-router-note")
        {
            info.entry("description").or_insert(description);
            changed = true;
        }
    }
    changed
}

fn normalize_provider_document(doc: &mut Value) -> Result<bool> {
    let mut changed = false;
    if let Some(providers) = doc.get_mut("providers") {
        if !providers.is_null() {
            let providers = providers.as_object_mut().context("invalid providers")?;
            for provider in providers.values_mut() {
                provider.as_object().context("invalid provider")?;
                match normalize_provider_auth(provider)? {
                    ProviderAuthNormalization::Unchanged => {}
                    ProviderAuthNormalization::Changed => changed = true,
                    ProviderAuthNormalization::Remove => {
                        provider
                            .as_object_mut()
                            .expect("validated provider object")
                            .remove(PROVIDER_AUTH_KEY);
                        changed = true;
                    }
                }
                let row = provider.as_object_mut().expect("validated provider object");
                if let Some(base) = row.get_mut("api_base") {
                    changed |= normalize_managed_reference(base);
                }
                if let Some(Value::Array(keys)) = row.get_mut("api_keys") {
                    for key in keys {
                        if let Some(value) = key.get_mut("value") {
                            changed |= normalize_managed_reference(value);
                        }
                    }
                }
            }
        }
    }
    if let Some(Value::Array(models)) = doc.get_mut("model_list") {
        changed |= migrate_model_descriptions(models);
        for model in models {
            let Some(params) = model.get_mut("litellm_params") else {
                continue;
            };
            for field in ["api_base", "api_key"] {
                if let Some(value) = params.get_mut(field) {
                    changed |= normalize_managed_reference(value);
                }
            }
        }
    }
    Ok(changed)
}

pub(crate) fn resolve(s: &str) -> Result<String> {
    match s.strip_prefix("os.environ/") {
        Some(k) => Ok(RUNTIME_ENVIRONMENT
            .get()
            .and_then(|values| values.read().ok()?.get(k).cloned())
            .map(Ok)
            .unwrap_or_else(|| env::var(k).context("missing configured variable"))?),
        None => Ok(s.into()),
    }
}

fn environment_value(variable: &str) -> Option<String> {
    RUNTIME_ENVIRONMENT
        .get()
        .and_then(|values| values.read().ok()?.get(variable).cloned())
        .or_else(|| env::var(variable).ok())
}

/// Read the proxy key the active document states, resolving environment
/// references and falling back to the published default exactly as the
/// original service and gateway do.
pub(crate) fn document_master_key(doc: &Value) -> Result<String> {
    let raw = text(&doc["general_settings"]["master_key"]);
    if let Some(variable) = raw.strip_prefix("os.environ/") {
        let variable = variable.trim();
        let value = environment_value(variable).unwrap_or_default();
        let value = value.trim();
        return Ok(if value.is_empty() {
            DEFAULT_MASTER_KEY.to_owned()
        } else {
            value.to_owned()
        });
    }
    let value = raw.trim();
    Ok(if value.is_empty() {
        DEFAULT_MASTER_KEY.to_owned()
    } else {
        value.to_owned()
    })
}

/// Resolve the credential a client writes to reach this machine's proxy.
/// Unlike the gateway's built-in default, an absent or malformed client key
/// is refused so the client is never handed a placeholder it cannot use.
pub(crate) fn local_api_key(doc: &Value) -> Option<String> {
    match host_key() {
        Ok(Some(key)) => return Some(key),
        Err(_) => return None,
        Ok(None) => {}
    }
    let configured = doc["general_settings"]["master_key"].as_str();
    let mut value = match configured {
        Some(raw) if raw.starts_with("os.environ/") => {
            let variable = raw.strip_prefix("os.environ/").unwrap_or_default().trim();
            (!variable.is_empty())
                .then(|| environment_value(variable))
                .flatten()
        }
        Some(raw) if !raw.is_empty() => Some(raw.to_owned()),
        _ => None,
    };
    if value.as_deref().is_none_or(str::is_empty) {
        value = environment_value("LITELLM_MASTER_KEY");
    }
    let value = value.unwrap_or_default().trim().to_owned();
    (!value.is_empty() && !value.contains(['\n', '\r'])).then_some(value)
}

static RUNTIME_ENVIRONMENT: OnceLock<RwLock<std::collections::HashMap<String, String>>> =
    OnceLock::new();

/// Bind process-local worker endpoints and ephemeral credentials so
/// `os.environ/...` references introduced at runtime resolve without writing
/// the worker bearer into the user's configuration file.
pub fn bind_runtime_environment(items: impl IntoIterator<Item = (String, String)>) {
    let values = RUNTIME_ENVIRONMENT.get_or_init(|| RwLock::new(std::collections::HashMap::new()));
    if let Ok(mut values) = values.write() {
        values.extend(items);
    }
}
pub fn unbind_runtime_environment(keys: impl IntoIterator<Item = &'static str>) {
    let Some(values) = RUNTIME_ENVIRONMENT.get() else {
        return;
    };
    if let Ok(mut values) = values.write() {
        for key in keys {
            values.remove(key);
        }
    }
}
pub fn gateway_profile() -> bool {
    env::var("YOUNG_ROUTER_HOST_PROFILE")
        .is_ok_and(|profile| profile.trim().eq_ignore_ascii_case("gateway"))
}

pub fn host_key_path() -> Option<PathBuf> {
    if !gateway_profile() {
        return None;
    }
    env::var_os("YOUNG_ROUTER_HOST_PROXY_KEY_FILE")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn valid_gateway_key(key: &str) -> bool {
    key != DEFAULT_MASTER_KEY && key.len() >= 12 && key.bytes().all(|b| b.is_ascii_graphic())
}

pub fn host_key() -> Result<Option<String>> {
    let Some(path) = host_key_path() else {
        return Ok(None);
    };
    let text = fs::read_to_string(path).context("cannot read gateway key file")?;
    let key = text.trim();
    ensure!(valid_gateway_key(key), "invalid gateway key file");
    Ok(Some(key.to_owned()))
}

// Only literal loopback URLs belong to the source machine. Managed endpoints
// resolve to a worker on this machine and must survive the projection.
fn literal_loopback(base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|addr| addr.is_loopback())
}
impl Config {
    pub fn fallback_targets<'a>(&'a self, model: &str, field: &str) -> Vec<&'a str> {
        let Some(edges) = self.doc["router_settings"][field].as_array() else {
            return vec![];
        };
        let targets = edges
            .iter()
            .find_map(|row| row.get(model))
            .or_else(|| edges.iter().find_map(|row| row.get("*")));
        targets
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|alias| self.resolve(alias))
            .collect()
    }
    pub fn group_deployment_count(&self, model: &str) -> usize {
        self.routes
            .iter()
            .filter(|route| route.name == model)
            .count()
    }
    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(raw.len() <= 8 * 1024 * 1024, "configuration too large");
        let doc: Value = serde_yaml::from_str(raw)
            .map_err(|e| anyhow::anyhow!("invalid YAML at {:?}", e.location()))?;
        Self::parse_document(doc)
    }

    fn parse_document(mut doc: Value) -> Result<Self> {
        let provider_metadata_normalized = normalize_provider_document(&mut doc)?;
        let key = match host_key()? {
            Some(k) => k,
            None => document_master_key(&doc)?,
        };
        ensure!(!key.is_empty(), "missing master_key");
        let gateway = gateway_profile();
        ensure!(
            !gateway || valid_gateway_key(&key),
            "invalid gateway master key"
        );
        if let Some(providers) = doc.get("providers") {
            for provider in providers.as_object().context("invalid providers")?.values() {
                ensure!(provider.is_object(), "invalid provider");
                let mut names = std::collections::HashSet::new();
                let mut ids = std::collections::HashSet::new();
                if let Some(keys) = provider.get("api_keys") {
                    for k in keys.as_array().context("invalid api_keys")? {
                        let name = text(&k["name"]);
                        ensure!(
                            !name.is_empty() && !text(&k["value"]).is_empty() && names.insert(name),
                            "invalid or duplicate key name"
                        );
                        ensure!(
                            k.get("enabled").is_none() && k.get("api_key").is_none(),
                            "unsupported key field"
                        );
                        if let Some(id) = k.get("id") {
                            ensure!(
                                !text(id).is_empty() && ids.insert(text(id)),
                                "invalid or duplicate key id"
                            );
                        }
                    }
                }
            }
        }
        let mut routes = vec![];
        let mut media_bases = std::collections::HashMap::new();
        let mut search_accounts =
            std::collections::HashMap::<(String, String), Arc<Mutex<Option<Instant>>>>::new();
        let mut ids = std::collections::HashSet::new();
        for (i, row) in doc["model_list"]
            .as_array()
            .context("expected model_list array")?
            .iter()
            .enumerate()
        {
            let info = &row["model_info"];
            let params = &row["litellm_params"];
            let provider = crate::providers::scalar_string(&info["provider"])
                .trim()
                .to_owned();
            let p = &doc["providers"][provider.as_str()];
            if p["enabled"] == false
                || info["x-young-router-model-enabled"] == false
                || row["enabled"] == false
            {
                continue;
            }
            let name = text(&row["model_name"]);
            let model = text(&params["model"]);
            let upstream = direct_upstream_model(model);
            let gate_model = managed_account_gate_model(model);
            ensure!(
                !name.is_empty() && !upstream.is_empty(),
                "missing model in row {i}"
            );
            let id = {
                let raw = crate::providers::scalar_string(&info["id"]);
                let raw = raw.trim();
                if raw.is_empty() {
                    format!("route-{i}")
                } else {
                    raw.to_owned()
                }
            };
            if info["id"].is_string() {
                ensure!(
                    id.len() == 8
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
                    "invalid deployment id in route {i}"
                );
            }
            ensure!(ids.insert(id.clone()), "duplicate deployment {id}");
            let route_base = crate::providers::scalar_string(&params["api_base"]);
            let provider_base = crate::providers::scalar_string(&p["api_base"]);
            let configured_base = if route_base.trim().is_empty() {
                provider_base.trim()
            } else {
                route_base.trim()
            };
            if gateway
                && (literal_loopback(provider_base.trim()) || literal_loopback(configured_base))
            {
                continue;
            }
            let mut unresolved_environment: Option<String> = None;
            let base = if configured_base.is_empty() {
                if info["route_key"]
                    .as_str()
                    .is_some_and(|keys| keys.contains("host=os.environ"))
                {
                    unresolved_environment = Some(String::new());
                    String::new()
                } else {
                    default_api_base_for_model(model)
                        .unwrap_or_default()
                        .to_owned()
                }
            } else if let Some(name) = configured_base
                .strip_prefix("os.environ/")
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                if environment_value(name).is_some_and(|value| !value.trim().is_empty()) {
                    resolve(configured_base)?
                } else {
                    unresolved_environment = Some(name.to_owned());
                    String::new()
                }
            } else {
                resolve(configured_base)?
            };
            if !base.is_empty() {
                let url = reqwest::Url::parse(&base)
                    .with_context(|| format!("invalid api_base in {id}"))?;
                ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none(),
                    "invalid api_base in {id}"
                );
            }
            let keys = crate::providers::provider_key_records(&provider, p);
            let unbound = crate::providers::unbound_model(info);
            let key_id = crate::providers::scalar_string(&info["x-young-router-provider-key-id"]);
            let key_id = key_id.trim();
            let named = crate::providers::scalar_string(&info["api_key_name"]);
            let named = named.trim();
            let explicit = crate::providers::scalar_string(&params["api_key"]);
            let explicit = explicit.trim();
            let selected = if unbound {
                None
            } else if !key_id.is_empty() {
                keys.iter().find(|key| key.id == key_id).or_else(|| {
                    (!named.is_empty())
                        .then(|| keys.iter().find(|key| key.name == named))
                        .flatten()
                })
            } else if !named.is_empty() {
                keys.iter().find(|key| key.name == named)
            } else {
                None
            };
            let selected_value = selected
                .map(|key| key.value.trim())
                .filter(|value| !value.is_empty());
            let requested_binding = !unbound && (!key_id.is_empty() || !named.is_empty());
            let secret = selected_value
                .or_else(|| (!explicit.is_empty()).then_some(explicit))
                .or_else(|| {
                    (!requested_binding || unbound)
                        .then(|| {
                            keys.iter()
                                .map(|key| key.value.trim())
                                .find(|value| !value.is_empty())
                        })
                        .flatten()
                })
                .unwrap_or("");
            let model_mode = ModelMode::declared(&info, params);
            let (image, video, audio) = if let Some(mode) = model_mode {
                mode.media_kind()
            } else {
                let (image, video, audio) =
                    crate::model_contexts::generation_kind_by_name(&upstream);
                let (public_image, public_video, public_audio) =
                    crate::model_contexts::generation_kind_by_name(&name);
                let video = video || public_video;
                (image || public_image || video, video, audio || public_audio)
            };
            media_bases.insert(id.clone(), (image, video, audio));
            let inferred_surface = crate::providers::inferred_surface(model);
            let mut wire = match text(&info["upstream_url_surface"]) {
                "openai/chat" => Wire::Chat,
                "openai/responses" => Wire::Responses,
                "anthropic" => Wire::Messages,
                "" if inferred_surface == "anthropic" => Wire::Messages,
                "" if inferred_surface == "openai/responses" => Wire::Responses,
                "" => Wire::Chat,
                _ => bail!("invalid protocol in {id}"),
            };
            if forces_responses_wire(model) && wire != Wire::Messages {
                wire = Wire::Responses;
            }
            let mode = crate::providers::scalar_string(&info["upstream_protocol_mode"]);
            let fixed = match mode.trim().to_ascii_lowercase().as_str() {
                "fixed" => true,
                "fallback" => false,
                "" => wire == Wire::Messages || inferred_surface == "openai/responses",
                _ => bail!("invalid protocol mode in {id}"),
            };
            let stated = match &info["max_concurrency"] {
                Value::Null => None,
                value
                    if value.is_string()
                        && crate::providers::scalar_string(value).trim().is_empty() =>
                {
                    None
                }
                value => {
                    let parsed = crate::providers::route_concurrency(value);
                    ensure!(!parsed.is_null(), "invalid concurrency");
                    Some(
                        parsed
                            .as_u64()
                            .context("invalid concurrency")?
                            .try_into()
                            .context("concurrency exceeds 4096")?,
                    )
                }
            };
            ensure!(
                stated.is_none_or(|cap: usize| cap <= 4096),
                "concurrency exceeds 4096"
            );
            let order = match if info["order"].is_null()
                || crate::providers::scalar_string(&info["order"])
                    .trim()
                    .is_empty()
            {
                &params["order"]
            } else {
                &info["order"]
            } {
                Value::Null => 0.,
                Value::Number(v) => v.as_f64().context("invalid order")?,
                Value::String(v) => v.trim().parse::<f64>().context("invalid order")?,
                _ => anyhow::bail!("invalid order"),
            };
            ensure!(order.is_finite(), "invalid order");
            let retry_order =
                crate::responses_request::deployment_order_from_sections(params, info);
            let key = resolve(secret)?;
            let search_rejected_at = search_accounts
                .entry((
                    crate::wire::endpoint_for(&base, "alpha/search"),
                    key.clone(),
                ))
                .or_default()
                .clone();
            let mut stored_info = info.clone();
            if let Some(name) = &unresolved_environment
                && let Some(object) = stored_info.as_object_mut()
            {
                object.insert(
                    "x-young-router-unresolved-environment".into(),
                    Value::String(name.clone()),
                );
            }
            routes.push(Route {
                native_gemini: model.starts_with("gemini/")
                    || params["custom_llm_provider"] == "gemini",
                search_rejected_at,
                id,
                name: name.into(),
                stored_model: model.into(),
                custom_provider: text(&params["custom_llm_provider"]).to_owned(),
                model_mode,
                upstream: upstream.into(),
                gate_model,
                base: base.trim_end_matches('/').into(),
                managed_provider: managed_provider_for_base(configured_base).map(str::to_owned),
                key,
                order,
                retry_order,
                info: stored_info,
                context: crate::providers::positive_int(&info["max_input_tokens"]),
                wire,
                fixed,
                media: AtomicU8::new(u8::from(image) | (u8::from(video) << 1)),
                audio,
                slots: Arc::new(crate::concurrency::Slots::new(stated)),
                state: Mutex::default(),
            });
        }
        routes.sort_by(|a, b| a.order.total_cmp(&b.order));
        let model_cost = crate::gateway::reasoning_capability::model_cost(&doc);
        Ok(Self {
            key,
            routes,
            doc,
            provider_metadata_normalized,
            model_cost,
            cursors: Default::default(),
            runtime_config: None,
            media_bases,
            media_cache_version: std::sync::atomic::AtomicU64::new(0),
        })
    }

    pub fn set_runtime_config(&mut self, path: &Path) {
        self.runtime_config = Some(path.to_path_buf());
        self.media_cache_version.store(0, Ordering::Relaxed);
        self.refresh_media_kinds();
        let state_directory = crate::concurrency::state_directory(path);
        let cooldown_path = crate::runtime_store::state::deployment_cooldown_path()
            .unwrap_or_else(|| state_directory.join("deployment-cooldowns.json"));
        for route in &self.routes {
            route.slots.configure(&format!("id:{}", route.id), path);
            route.state.lock().unwrap().shared_state = Some(cooldown_path.clone());
        }
    }

    /// Refresh route modality flags from the current context cache.
    ///
    /// Provider catalog reads and probes can record new image or video
    /// generators after this configuration was published. Reading those
    /// findings when a gateway request enters keeps its route view current
    /// without rebuilding the configuration.
    pub(crate) fn refresh_media_kinds(&self) {
        let Some(path) = self.runtime_config.as_deref() else {
            return;
        };
        // A newly published Config starts cold. Only changes in the shared model
        // registry can alter media flags for this fixed set of deployments.
        let generation = crate::model_contexts::media_cache_generation(path);
        if generation != 0 && self.media_cache_version.load(Ordering::Acquire) == generation {
            return;
        }
        let metadata = crate::model_contexts::ListingMetadata::new(&self.doc, Some(path));
        for route in &self.routes {
            let (base_image, base_video, _) = self.media_bases.get(&route.id).copied().unwrap_or((
                route.image(),
                route.video(),
                route.audio,
            ));
            if route.model_mode.is_some() {
                route.media.store(
                    u8::from(base_image) | (u8::from(base_video) << 1),
                    Ordering::Relaxed,
                );
                continue;
            }
            let (remembered_image, remembered_video, _) =
                metadata.media_generation(&route.name, &route.stored_model);
            let video = base_video || remembered_video;
            // A video route is still a generation route for routing and
            // model-list filtering; video retains precedence in the displayed
            // mode and probe surface.
            let image = base_image || video || remembered_image;
            route
                .media
                .store(u8::from(image) | (u8::from(video) << 1), Ordering::Relaxed);
        }
        self.media_cache_version
            .store(generation, Ordering::Release);
    }

    pub(crate) fn base_media_kind(&self, id: &str) -> (bool, bool, bool) {
        self.media_bases
            .get(id)
            .copied()
            .unwrap_or((false, false, false))
    }

    pub fn unknown_context_window(&self) -> u64 {
        crate::model_contexts::unknown_context_window_for(self.runtime_config.as_deref())
    }

    /// Parse a staged provider draft for preflight validation.
    ///
    /// Relay-backed key slots intentionally carry no credential until Apply
    /// materializes them from the station.  The running configuration remains
    /// strict; only the draft projection receives a temporary placeholder so
    /// model routes can be staged against an otherwise complete document.
    pub fn parse_draft(raw: &str) -> Result<Self> {
        const PLACEHOLDER: &str = "young-router-preflight-placeholder";
        ensure!(raw.len() <= 8 * 1024 * 1024, "configuration too large");
        let mut original: Value = serde_yaml::from_str(raw)
            .map_err(|e| anyhow::anyhow!("invalid YAML at {:?}", e.location()))?;
        let provider_metadata_normalized = normalize_provider_document(&mut original)?;
        let mut candidate = original.clone();
        if let Some(providers) = candidate
            .get_mut("providers")
            .and_then(Value::as_object_mut)
        {
            for provider in providers.values_mut() {
                let slots = provider
                    .get("x-young-router-relay-keys")
                    .and_then(|value| value.get("slots"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if slots.is_empty() && provider.get("api_keys").is_none() {
                    continue;
                }
                if provider.get("api_keys").is_none_or(Value::is_null) {
                    if slots.is_empty() {
                        continue;
                    }
                    provider["api_keys"] = serde_json::json!([]);
                }
                let keys = provider
                    .get_mut("api_keys")
                    .and_then(Value::as_array_mut)
                    .context("invalid api_keys")?;
                for key in keys.iter_mut() {
                    if text(&key["value"]).is_empty() {
                        key["value"] = PLACEHOLDER.into();
                    }
                }
                for slot in slots {
                    if slot["source"]["kind"] != "relay" {
                        continue;
                    }
                    let name = text(&slot["api_key_name"]);
                    if name.is_empty() {
                        continue;
                    }
                    if let Some(key) = keys.iter_mut().find(|key| text(&key["name"]) == name) {
                        if text(&key["value"]).is_empty() {
                            key["value"] = PLACEHOLDER.into();
                        }
                    } else {
                        keys.push(serde_json::json!({
                            "name": name,
                            "value": PLACEHOLDER,
                        }));
                    }
                }
            }
        }
        let mut config = Self::parse_document(candidate)?;
        config.doc = original;
        config.provider_metadata_normalized = provider_metadata_normalized;
        Ok(config)
    }
}

/// The managed integration a route's configured base points at.  The catalog
/// read belongs to this account, not to every route that happens to share the
/// upstream model id.
pub(crate) fn managed_provider_for_base(configured_base: &str) -> Option<&'static str> {
    let configured_base = configured_base.trim();
    let value = canonical_managed_reference(configured_base).unwrap_or(configured_base);
    if value.is_empty() {
        return None;
    }
    let raw = value
        .strip_prefix("os.environ/")
        .map(str::trim)
        .unwrap_or(value);
    if let Some(provider) = match raw {
        "YOUNG_ROUTER_WORKBUDDY_BASE" => Some("workbuddy"),
        "YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE" => Some("workbuddy-global"),
        "YOUNG_ROUTER_OUR_FREE_MODEL_BASE" => Some("our-free-model"),
        "YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE" => Some("our-free-model-kilo"),
        _ => None,
    } {
        return Some(provider);
    }
    let lower = value.to_ascii_lowercase();
    if lower.contains("/workbuddy-global/") || lower.ends_with("/workbuddy-global") {
        Some("workbuddy-global")
    } else if lower.contains("/workbuddy/") || lower.ends_with("/workbuddy") {
        Some("workbuddy")
    } else {
        None
    }
}

fn default_api_base_for_model(model: &str) -> Option<&'static str> {
    let model = model.trim().to_ascii_lowercase();
    let provider = model.split_once('/')?.0;
    Some(match provider {
        "openai" | "chatgpt" => "https://api.openai.com/v1",
        "anthropic" => "https://api.anthropic.com",
        "gemini" => "https://generativelanguage.googleapis.com/v1beta/openai",
        "xai" => "https://api.x.ai/v1",
        "deepseek" => "https://api.deepseek.com/beta",
        "mistral" => "https://api.mistral.ai/v1",
        "groq" => "https://api.groq.com/openai/v1",
        "openrouter" => "https://openrouter.ai/api/v1",
        "perplexity" => "https://api.perplexity.ai",
        "together_ai" => "https://api.together.xyz/v1",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_modes_parse_aliases_and_resolve_media_kinds() {
        for (input, mode, media) in [
            ("responses", "chat", (false, false, false)),
            ("embeddings", "embedding", (false, false, false)),
            ("image_edit", "image_generation", (true, false, false)),
            ("video_generation", "video_generation", (true, true, false)),
            (
                "audio_transcription",
                "audio_generation",
                (false, false, true),
            ),
        ] {
            let parsed = ModelMode::parse(input).unwrap();
            assert_eq!(parsed.mode(), mode, "{input}");
            assert_eq!(parsed.media_kind(), media, "{input}");
        }
        assert_eq!(ModelMode::parse("auto"), None);
    }

    #[cfg(unix)]
    #[test]
    fn save_refuses_links_and_non_regular_targets_without_replacing_them() {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.json");
        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(save(&link, "new").is_err());
        assert!(link.is_symlink());
        assert!(!target.exists());
        save(&target, "original").unwrap();
        assert!(save(&link, "new").is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
        let socket = dir.path().join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        assert!(save(&socket, "new").is_err());
        assert!(std::os::unix::net::UnixStream::connect(&socket).is_ok());
    }

    const SAMPLE: &str = r#"general_settings:
  master_key: sk-router
providers:
  station:
    api_base: https://relay.example/v1
    api_keys:
      - name: Main
        value: sk-upstream
model_list:
  - model_name: CaseSensitive
    litellm_params:
      model: openai/gpt-4.1
      order: 2
    model_info:
      id: abcdef12
      provider: station
      api_key_name: Main
      max_input_tokens: 1000000
  - model_name: CaseSensitive
    litellm_params:
      model: openai/gpt-4.1-mini
      order: 1
    model_info:
      id: bcdef123
      provider: station
      api_key_name: Main
"#;
    #[test]
    fn preserves_case_order_context_and_upstream_secret() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!(c.key, "sk-router");
        assert_eq!(c.routes.len(), 2);
        assert_eq!(c.routes[0].upstream, "gpt-4.1-mini");
        assert_eq!(c.routes[1].context, Some(1_000_000));
        assert_eq!(c.routes[0].key, "sk-upstream");
        assert!(c.resolve("casesensitive").is_none());
    }
    #[test]
    fn rejects_invalid_api_base() {
        let s = SAMPLE.replace("https://relay.example/v1", "file:///etc");
        assert!(Config::parse(&s).is_err());
    }
    #[test]
    fn uses_openai_default_endpoint_when_provider_and_route_omit_api_base() {
        let raw = r#"general_settings: {master_key: client}
providers:
  custom: {enabled: true, api_keys: [], x-young-router-provider-source: {kind: custom}}
model_list:
  - model_name: Sample
    litellm_params: {model: openai/Sample}
    model_info: {id: abcdef12, provider: custom, x-young-router-key-binding: unbound}
"#;
        let config = Config::parse(raw).unwrap();
        assert_eq!(config.routes[0].base, "https://api.openai.com/v1");
        assert!(config.doc["providers"]["custom"].get("api_base").is_none());
        assert!(
            config.doc["model_list"][0]["litellm_params"]
                .get("api_base")
                .is_none()
        );
    }

    #[test]
    fn missing_or_environment_derived_master_key_matches_the_original_default() {
        let config = Config::parse("providers: {}\nmodel_list: []\n").unwrap();
        assert_eq!(config.key, DEFAULT_MASTER_KEY);

        let missing = Config::parse(
            "providers: {}\nmodel_list: []\ngeneral_settings:\n  master_key: os.environ/YR_MISSING_KEY_92E3\n",
        )
        .unwrap();
        assert_eq!(missing.key, DEFAULT_MASTER_KEY);
    }
    #[test]
    fn local_api_key_requires_a_usable_explicit_or_runtime_bound_key() {
        assert_eq!(
            local_api_key(&serde_json::json!({
                "general_settings": {"master_key": "sk-explicit"}
            }))
            .as_deref(),
            Some("sk-explicit")
        );
        assert_eq!(
            local_api_key(&serde_json::json!({
                "general_settings": {"master_key": "sk-a\nsk-b"}
            })),
            None
        );
        bind_runtime_environment([(
            "YR_CONFIG_BOUND_LOCAL_KEY_7C3E".to_owned(),
            "sk-bound".to_owned(),
        )]);
        assert_eq!(
            local_api_key(&serde_json::json!({
                "general_settings": {
                    "master_key": "os.environ/YR_CONFIG_BOUND_LOCAL_KEY_7C3E"
                }
            }))
            .as_deref(),
            Some("sk-bound")
        );
        unbind_runtime_environment(["YR_CONFIG_BOUND_LOCAL_KEY_7C3E"]);
        assert_eq!(
            local_api_key(&serde_json::json!({
                "general_settings": {
                    "master_key": "os.environ/YR_CONFIG_BOUND_LOCAL_KEY_7C3E"
                }
            })),
            None
        );
    }
    #[test]
    fn gateway_only_parks_literal_loopback_hosts() {
        assert!(literal_loopback("http://127.0.0.1/v1"));
        assert!(literal_loopback("http://LOCALHOST.:12390"));
        assert!(literal_loopback("http://[::1]:12390/v1"));
        assert!(!literal_loopback(
            "https://localhost.example.test/127.0.0.1"
        ));
        assert!(!literal_loopback("os.environ/YR_MANAGED_WORKER"));
    }
    #[test]
    fn uses_anthropic_default_endpoint_when_provider_and_route_omit_api_base() {
        let raw = r#"general_settings: {master_key: client}
providers:
  custom: {enabled: true, api_keys: [], x-young-router-provider-source: {kind: custom}}
model_list:
  - model_name: Claude
    litellm_params: {model: anthropic/claude-3-7-sonnet}
    model_info: {id: abcdef12, provider: custom, x-young-router-key-binding: unbound}
"#;
        let config = Config::parse(raw).unwrap();
        assert_eq!(config.routes[0].base, "https://api.anthropic.com");
    }
    #[test]
    fn uses_litellm_compatible_default_endpoints_for_supported_model_prefixes() {
        for (model, expected) in [
            ("openai/example", "https://api.openai.com/v1"),
            ("anthropic/claude", "https://api.anthropic.com"),
            (
                "gemini/gemini-2.5-flash",
                "https://generativelanguage.googleapis.com/v1beta/openai",
            ),
            ("xai/grok-4", "https://api.x.ai/v1"),
            ("deepseek/deepseek-chat", "https://api.deepseek.com/beta"),
            ("mistral/mistral-large", "https://api.mistral.ai/v1"),
            (
                "groq/llama-3.3-70b-versatile",
                "https://api.groq.com/openai/v1",
            ),
            (
                "openrouter/meta-llama/llama-3.3",
                "https://openrouter.ai/api/v1",
            ),
            ("perplexity/sonar", "https://api.perplexity.ai"),
            (
                "together_ai/meta-llama/Llama-3",
                "https://api.together.xyz/v1",
            ),
        ] {
            assert_eq!(default_api_base_for_model(model), Some(expected), "{model}");
        }
        assert_eq!(default_api_base_for_model("custom/provider/model"), None);
    }
    #[test]
    fn preserves_unknown_provider_prefix_without_inventing_an_endpoint() {
        let raw = r#"general_settings: {master_key: client}
providers:
  custom: {enabled: true, api_keys: [], x-young-router-provider-source: {kind: custom}}
model_list:
  - model_name: Unknown
    litellm_params: {model: custom/provider-model}
    model_info: {id: abcdef12, provider: custom, x-young-router-key-binding: unbound}
"#;
        let config = Config::parse(raw).unwrap();
        assert_eq!(config.routes[0].base, "");
    }
    #[test]
    fn distinguishes_stored_display_probe_and_direct_model_names() {
        assert_eq!(
            direct_upstream_model("openrouter/deepseek-v4.1"),
            "openrouter/deepseek-v4.1"
        );
        assert_eq!(
            probe_model_name("openrouter/deepseek-v4.1"),
            "deepseek-v4.1"
        );
        assert_eq!(direct_upstream_model("openai/gpt-4.1"), "gpt-4.1");
        assert_eq!(direct_upstream_model("azure/gpt-4o"), "azure/gpt-4o");
        assert_eq!(direct_upstream_model("openai/responses/example"), "example");
        assert_eq!(
            probe_model_name("openai/responses/example"),
            "responses/example"
        );
        assert_eq!(
            display_upstream_model_name("openai/responses/example"),
            "responses/example"
        );
        assert_eq!(
            display_upstream_model_name("openrouter/openai/gpt-4o"),
            "openrouter/openai/gpt-4o"
        );
        assert_eq!(
            direct_upstream_model("custom/tenant-model"),
            "custom/tenant-model"
        );
        assert_eq!(probe_model_name("custom/tenant-model"), "tenant-model");
    }
    #[test]
    fn routes_keep_adapter_identity_separate_from_probe_and_http_models() {
        let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: openai-route
    litellm_params: {model: openai/gpt-4.1}
    model_info: {id: 11111111, provider: relay, api_key_name: primary, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}
  - model_name: openrouter-route
    litellm_params: {model: openrouter/openai/gpt-4o}
    model_info: {id: 22222222, provider: relay, api_key_name: primary, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}
  - model_name: azure-route
    litellm_params: {model: azure/gpt-4o}
    model_info: {id: 33333333, provider: relay, api_key_name: primary, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}
  - model_name: namespaced-route
    litellm_params: {model: openai/meta-llama/Llama-3-70b}
    model_info: {id: 44444444, provider: relay, api_key_name: primary, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}
  - model_name: responses-route
    litellm_params: {model: openai/responses/example}
    model_info: {id: 55555555, provider: relay, api_key_name: primary, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}
  - model_name: responses-anthropic
    litellm_params: {model: openai/responses/example}
    model_info: {id: 66666666, provider: relay, api_key_name: primary, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}
"#;
        let config = Config::parse(raw).unwrap();
        let route = |name: &str| {
            config
                .routes
                .iter()
                .find(|route| route.name == name)
                .unwrap()
        };
        let openai = route("openai-route");
        assert_eq!(openai.stored_model, "openai/gpt-4.1");
        assert_eq!(openai.upstream, "gpt-4.1");
        assert_eq!(openai.probe_model(), "gpt-4.1");
        assert_eq!(openai.display_model(), "gpt-4.1");

        let openrouter = route("openrouter-route");
        assert_eq!(openrouter.stored_model, "openrouter/openai/gpt-4o");
        assert_eq!(openrouter.upstream, "openrouter/openai/gpt-4o");
        assert_eq!(openrouter.probe_model(), "openai/gpt-4o");
        assert_eq!(openrouter.display_model(), "openrouter/openai/gpt-4o");
        assert_eq!(
            openrouter.upstream_model_for(Wire::Messages, Wire::Messages),
            "openrouter/openai/gpt-4o"
        );

        let azure = route("azure-route");
        assert_eq!(azure.upstream, "azure/gpt-4o");
        assert_eq!(azure.probe_model(), "gpt-4o");
        assert_eq!(azure.display_model(), "azure/gpt-4o");
        assert_eq!(
            azure.upstream_model_for(Wire::Messages, Wire::Messages),
            "azure/gpt-4o"
        );

        let namespaced = route("namespaced-route");
        assert_eq!(namespaced.upstream, "meta-llama/Llama-3-70b");
        assert_eq!(namespaced.probe_model(), "meta-llama/Llama-3-70b");
        assert_eq!(namespaced.display_model(), "meta-llama/Llama-3-70b");

        let responses = route("responses-route");
        assert_eq!(responses.stored_model, "openai/responses/example");
        assert_eq!(responses.upstream, "example");
        assert_eq!(responses.probe_model(), "responses/example");
        assert_eq!(responses.display_model(), "responses/example");
        assert_eq!(
            responses.upstream_model_for(Wire::Responses, Wire::Responses),
            "example"
        );
        assert_eq!(
            responses.upstream_model_for(Wire::Chat, Wire::Chat),
            "example"
        );
        assert_eq!(
            responses.upstream_model_for(Wire::Messages, Wire::Messages),
            "responses/example"
        );
        assert_eq!(
            responses.upstream_model_for(Wire::Chat, Wire::Messages),
            "example"
        );
        assert_eq!(responses.wire, Wire::Responses);
        assert!(responses.fixed);
        assert!(responses.forces_responses_wire());

        let anthropic = route("responses-anthropic");
        assert_eq!(anthropic.upstream, "example");
        assert_eq!(anthropic.probe_model(), "responses/example");
        assert_eq!(anthropic.wire, Wire::Messages);
        assert!(anthropic.fixed);
    }
    #[test]
    fn resolves_env_references() {
        assert_eq!(
            resolve("os.environ/PATH").unwrap(),
            std::env::var("PATH").unwrap()
        );
    }

    #[test]
    fn recognizes_camel_case_generation_families() {
        let raw = r#"
general_settings: {master_key: sk-router}
model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4.1, api_base: https://relay.example/v1, api_key: key}
  - model_name: picture
    litellm_params: {model: openai/MF-MuseImage2, api_base: https://relay.example/v1, api_key: key}
  - model_name: clip
    litellm_params: {model: openai/MF-MuseVideo2, api_base: https://relay.example/v1, api_key: key}
  - model_name: voice
    litellm_params: {model: openai/MF-SeedAudio-1.5, api_base: https://relay.example/v1, api_key: key}
"#;
        let config = Config::parse(raw).unwrap();
        let route = |name: &str| {
            config
                .routes
                .iter()
                .find(|route| route.name == name)
                .unwrap()
        };
        assert!(!route("chat").image() && !route("chat").video() && !route("chat").audio);
        assert!(route("picture").image() && !route("picture").video() && !route("picture").audio);
        assert!(route("clip").video() && !route("clip").audio);
        assert!(route("voice").audio && !route("voice").video());
    }

    #[test]
    fn runtime_generator_memory_classifies_image_and_video_routes() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("router.yaml");
        let raw = r#"
general_settings: {master_key: sk-router}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: remembered-image
    litellm_params: {model: openai/new-painter}
    model_info: {id: 1234abcd, provider: relay, api_key_name: primary}
  - model_name: remembered-video
    litellm_params: {model: openai/new-cog}
    model_info: {id: 1234abce, provider: relay, api_key_name: primary}
  - model_name: plain-chat
    litellm_params: {model: openai/plain-model}
    model_info: {id: 1234abcf, provider: relay, api_key_name: primary}
"#;
        fs::write(&config_path, raw).unwrap();
        crate::model_contexts::remember_listing_generators(
            &config_path,
            &["new-cog".to_owned()],
            &["new-painter".to_owned()],
        );
        let mut config = Config::parse(raw).unwrap();
        config.set_runtime_config(&config_path);
        let route = |name: &str| {
            config
                .routes
                .iter()
                .find(|route| route.name == name)
                .unwrap()
        };
        assert!(route("remembered-image").image());
        assert!(!route("remembered-image").video());
        assert!(route("remembered-video").image());
        assert!(route("remembered-video").video());
        assert!(!route("plain-chat").image());
        assert!(!route("plain-chat").video());

        let listing = config.listing("/v1/models", false, false);
        let rows = listing["data"].as_array().unwrap();
        let row = |name: &str| {
            rows.iter()
                .find(|row| row["id"] == name)
                .unwrap_or_else(|| panic!("missing {name}: {listing}"))
        };
        assert_eq!(row("remembered-image")["mode"], "image_generation");
        assert_eq!(row("remembered-image")["conversation"], false);
        assert_eq!(row("remembered-video")["mode"], "video_generation");
        assert_eq!(row("remembered-video")["conversation"], false);
        assert!(row("plain-chat").get("mode").is_none());
        assert!(row("plain-chat").get("conversation").is_none());

        let cache_path = directory.path().join("model-contexts.json");
        let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        cache["image_generators"]["new-painter"] = false.into();
        cache["video_generators"]["new-cog"] = false.into();
        std::thread::sleep(std::time::Duration::from_millis(2));
        fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
        config.refresh_media_kinds();
        let refreshed = |name: &str| {
            config
                .routes
                .iter()
                .find(|route| route.name == name)
                .unwrap()
        };
        assert!(!refreshed("remembered-image").image());
        assert!(!refreshed("remembered-video").image());
        assert!(!refreshed("remembered-video").video());
    }

    #[test]
    fn retired_provider_auth_kinds_and_workbuddy_references_are_canonicalized() {
        let raw = r#"
general_settings: {master_key: client}
providers:
  ofm:
    enabled: false
    api_base: https://example.test/v1
    api_keys: [{name: our-free-model-local, value: fixture-key}]
    x-young-router-provider-auth: {kind: opencode2dsh_login, credential_ref: provider-auth-a}
  wbi:
    enabled: false
    api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_BASE
    api_keys: [{name: workbuddy-local, value: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_KEY}]
    x-young-router-provider-auth: {kind: workbuddy_ai_login, credential_ref: provider-auth-b}
  claude:
    enabled: false
    api_base: https://claude.example/v1
    api_keys: [{name: legacy, value: fixture-claude}]
    x-young-router-provider-auth: {kind: claude_login, credential_ref: provider-auth-c}
model_list:
  - model_name: workbuddy-model
    litellm_params:
      model: openai/workbuddy-local
      api_base: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_BASE
      api_key: os.environ/YOUNG_ROUTER_WORKBUDDY_AI_KEY
    model_info: {id: a1b2c3d4, provider: wbi}
"#;
        let config = Config::parse(raw).unwrap();
        assert!(config.provider_metadata_normalized);
        assert_eq!(
            config.doc["providers"]["ofm"][PROVIDER_AUTH_KEY]["kind"],
            "our_free_model_login"
        );
        assert_eq!(
            config.doc["providers"]["ofm"][PROVIDER_AUTH_KEY]["credential_ref"],
            "provider-auth-a"
        );
        assert_eq!(
            config.doc["providers"]["wbi"][PROVIDER_AUTH_KEY]["kind"],
            "workbuddy_global_login"
        );
        assert_eq!(
            config.doc["providers"]["wbi"]["api_base"],
            WORKBUDDY_GLOBAL_BASE
        );
        assert_eq!(
            config.doc["providers"]["wbi"]["api_keys"][0]["value"],
            WORKBUDDY_GLOBAL_KEY
        );
        assert_eq!(
            config.doc["model_list"][0]["litellm_params"]["api_base"],
            WORKBUDDY_GLOBAL_BASE
        );
        assert_eq!(
            config.doc["model_list"][0]["litellm_params"]["api_key"],
            WORKBUDDY_GLOBAL_KEY
        );
        assert!(
            config.doc["providers"]["claude"]
                .get(PROVIDER_AUTH_KEY)
                .is_none()
        );
        assert_eq!(
            managed_provider_for_base(WORKBUDDY_AI_BASE),
            Some("workbuddy-global")
        );

        let draft = Config::parse_draft(raw).unwrap();
        assert!(draft.provider_metadata_normalized);
        assert_eq!(
            draft.doc["providers"]["ofm"][PROVIDER_AUTH_KEY]["kind"],
            "our_free_model_login"
        );
    }

    #[test]
    fn legacy_route_notes_migrate_to_public_descriptions_without_exposing_remarks() {
        let raw = r#"
general_settings: {master_key: client}
providers:
  demo: {api_base: https://example.test/v1}
model_list:
  - model_name: Alpha
    litellm_params: {model: openai/alpha}
    model_info: {id: a1b2c3d4, provider: demo, x-young-router-note: Public description, remark: Private remark}
"#;
        let config = Config::parse(raw).unwrap();
        assert!(config.provider_metadata_normalized);
        let info = &config.doc["model_list"][0]["model_info"];
        assert_eq!(info["description"], "Public description");
        assert_eq!(info["remark"], "Private remark");
        assert!(info.get("x-young-router-note").is_none());
        let listing = config.listing("/v1/models", false, false);
        let row = listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "Alpha")
            .unwrap();
        assert_eq!(row["description"], "Public description");
        assert!(row.get("remark").is_none());
    }

    #[test]
    fn unknown_or_invalid_provider_auth_metadata_is_refused() {
        for auth in [
            "{kind: not_a_login_kind, credential_ref: fixture}",
            "{kind: api_key, credential_ref: fixture}",
            "{kind: workbuddy_login, unexpected: true}",
            "[workbuddy_login]",
        ] {
            let raw = format!(
                "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    enabled: false\n    api_base: https://example.test/v1\n    x-young-router-provider-auth: {auth}\nmodel_list: []\n"
            );
            assert!(Config::parse(&raw).is_err(), "{auth}");
        }
    }
}
