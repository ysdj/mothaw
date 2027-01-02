use crate::{
    App,
    config::{Config, DEFAULT_MASTER_KEY, save, token},
    providers,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

const EDITOR_CAPABILITY_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const MAX_EDITOR_CAPABILITIES: usize = 32;

struct WebDavEditor {
    session: String,
    expires_at: std::time::Instant,
}

pub struct Core {
    dav: Option<crate::webdav::Draft>,
    runtime_draft: Option<crate::runtime::Draft>,
    language_draft: Option<crate::language::Draft>,
    pub(crate) relay: crate::relay::Relay,
    clients: crate::clients::Documents,
    pub rev: u64,
    settings_revision: u64,
    pub packages: crate::package::Store,
    base: u64,
    instance: String,
    original: String,
    disabled: Option<String>,
    staged_disabled: Option<Option<String>>,
    draft: Option<String>,
    master_key_draft: Option<String>,
    master_key_base: Option<String>,
    webdav_editors: std::collections::HashMap<String, WebDavEditor>,
    probe_overlay: std::collections::HashMap<String, Value>,
    probe_seq: u64,
    pending_probes: std::collections::HashMap<String, u64>,
    action_summaries: serde_json::Map<String, Value>,
    pending_provider_keys: Vec<PendingProviderKey>,
    listing_windows: std::collections::BTreeMap<String, std::collections::BTreeMap<String, u64>>,
    listing_lanes: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    disk: DiskTracker,
    runtime_disk: RuntimeDiskBaseline,
    service_intent: String,
    metadata_loaded: bool,
    head_revision: Arc<AtomicU64>,
}

pub(crate) struct CoreLock(std::sync::Mutex<Core>);

impl CoreLock {
    pub(crate) fn new(core: Core) -> Self {
        Self(std::sync::Mutex::new(core))
    }

    pub(crate) fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, Core>> {
        match self.0.lock() {
            Ok(core) => Ok(core),
            Err(poisoned) => {
                let mut core = poisoned.into_inner();
                self.0.clear_poison();
                core.recover_after_poison();
                Ok(core)
            }
        }
    }

    pub(crate) fn try_lock(&self) -> std::sync::TryLockResult<std::sync::MutexGuard<'_, Core>> {
        match self.0.try_lock() {
            Ok(core) => Ok(core),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                let mut core = poisoned.into_inner();
                self.0.clear_poison();
                core.recover_after_poison();
                Ok(core)
            }
            result => result,
        }
    }
}

#[derive(Clone)]
pub(crate) struct CachedSnapshot {
    pub(crate) result: Value,
    pub(crate) projected_revision: u64,
}

impl CachedSnapshot {
    pub(crate) fn fallback(&self, head_revision: u64) -> Value {
        let mut result = self.result.clone();
        result["snapshot"]["revision"] = head_revision.into();
        result["snapshot"]["projected_revision"] =
            self.projected_revision.min(head_revision).into();
        result
    }

    pub(crate) fn fallback_if_current(&self, head_revision: u64) -> Option<Value> {
        (self.projected_revision == head_revision).then(|| self.fallback(head_revision))
    }
}
pub type Failure = (&'static str, &'static str);
const INVALID: Failure = ("invalid_config", "Configuration validation failed");
const CONFLICT: Failure = (
    "revision_conflict",
    "Configuration changed; reload before editing",
);
const IO: Failure = ("persistence_error", "Cannot read or save configuration");
const BAD: Failure = ("invalid_request", "Invalid operation parameters");
const INVALID_EDITOR: Failure = ("invalid_editor", "The requested editor is unavailable");
const UNAPPLIED_PROVIDER_CHANGES: Failure = (
    "unapplied_changes",
    "Apply or discard provider changes before making this edit",
);
pub(crate) const IMMEDIATE_PROVIDER_ACTIONS: &[&str] = &[
    "model_patch",
    "patch_model",
    "model_add",
    "add_model",
    "model_add_many",
    "model_import_service_catalog",
    "model_select_relay_resource",
    "provider_import_relay_key",
    "provider_select_relay_station",
    "provider_relay_station_update",
    "provider_relay_account_remove",
    "provider_add",
    "service_provider_add",
    "model_duplicate",
    "model_delete",
    "delete_model",
    "model_delete_many",
    "delete_models",
    "model_move_provider",
    "public_model_patch",
    "public_models_patch",
    "public_model_delete",
    "public_models_delete",
    "delete_public_model",
    "routes_reorder_group",
    "route_reorder_group",
    "provider_patch",
    "patch_provider",
    "service_provider_patch",
    "service_patch_provider",
    "provider_key_add",
    "provider_key_patch",
    "provider_key_delete",
    "provider_delete",
    "delete_provider",
    "service_provider_delete",
    "service_delete_provider",
];
const SECRET_INVALID: Failure = (
    "invalid_secret",
    "The requested secret field is unavailable",
);
const SECRET_VALUE_INVALID: Failure = ("invalid_secret", "The secret value is invalid");
const SECRET_REQUIRES_NATIVE: Failure = (
    "secret_requires_native",
    "Use the native secure input for this secret field",
);
const CODE_EDITOR_REQUIRED: Failure = (
    "secret_requires_native",
    "Use the versioned code editor for this document",
);
const DOMAIN_REQUIRED: Failure = ("invalid_domain", "A settings domain is required");
const WIZARD_KEY_TARGET_PREFIX: &str = "__wizard_provider__";
const API_KEY_TARGET_SEPARATOR: char = '\x1f';
const MAX_PENDING_PROVIDER_KEYS: usize = 4;
const PENDING_PROVIDER_KEY_TTL: std::time::Duration = std::time::Duration::from_secs(600);

struct PendingProviderKey {
    token: String,
    session: String,
    values: Vec<(String, String)>,
    expires_at: std::time::Instant,
}
const LAUNCH_BACKGROUND_STATE_FILE_ENV: &str = "YOUNG_ROUTER_LAUNCH_BACKGROUND_STATE_FILE";
const CONFIG_DOMAINS: [&str; 10] = [
    "providers_models",
    "codex",
    "runtime",
    "webdav",
    "claude",
    "antigravity",
    "clients",
    "language",
    "relay_accounts",
    "logs",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DiskRecord {
    initialized: bool,
    changed: bool,
    generation: u64,
    keep_draft: bool,
    identity: Option<String>,
    baseline: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskObservation {
    Unchanged,
    Dirty,
    Reload,
}

impl DiskRecord {
    fn observe(&mut self, identity: String, changed: bool, dirty: bool) -> DiskObservation {
        if !self.initialized {
            self.initialized = true;
            self.identity = Some(identity.clone());
            self.baseline = Some(identity);
            self.changed = false;
            self.keep_draft = false;
            return DiskObservation::Unchanged;
        }
        let identity_changed = self.identity.as_deref() != Some(identity.as_str());
        if changed && (!self.changed || identity_changed) {
            self.generation = self.generation.saturating_add(1);
            self.keep_draft = false;
        }
        self.identity = Some(identity);
        if !changed {
            self.changed = false;
            self.keep_draft = false;
            return DiskObservation::Unchanged;
        }
        self.changed = true;
        if dirty {
            self.keep_draft = false;
            DiskObservation::Dirty
        } else {
            self.keep_draft = false;
            DiskObservation::Reload
        }
    }

    fn accept_baseline(&mut self, identity: Option<String>) {
        self.initialized = true;
        self.identity = identity.clone();
        self.baseline = identity;
        self.changed = false;
        self.keep_draft = false;
    }

    fn confirm_overwrite(&mut self) {
        self.baseline = self.identity.clone();
        self.changed = false;
        self.keep_draft = true;
    }

    fn finish_reload(&mut self, baseline_identity: String) {
        // The original keeps the pre-reload identity in the public conflict
        // tracker and adopts the reloaded adapter's state as the next
        // comparison baseline.  Keeping those two values separate prevents a
        // reload that moves the observed bytes (for example a host key mode
        // change) from manufacturing a second generation.
        self.initialized = true;
        self.baseline = Some(baseline_identity);
        self.changed = false;
        self.keep_draft = false;
    }

    fn as_json(&self) -> Value {
        json!({
            "changed": self.changed,
            "generation": self.generation,
            "keep_draft": self.keep_draft,
        })
    }
}

#[derive(Default)]
struct DiskTracker {
    records: BTreeMap<String, DiskRecord>,
}

struct DiskProbe {
    identity: String,
    changed: bool,
}

#[derive(Clone, Debug, Default)]
struct RuntimeDiskBaseline {
    settings: Option<Vec<u8>>,
    master_file: Option<Vec<u8>>,
    key: String,
    host_path: Option<std::path::PathBuf>,
}

fn update_bytes_identity(hasher: &mut Sha256, label: &[u8], bytes: Option<&[u8]>) {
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

fn regular_file_bytes(path: &std::path::Path) -> Result<Option<Vec<u8>>, ()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::read(path).map(Some).map_err(|_| ()),
        Ok(_) => Err(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn follow_file_bytes(path: &std::path::Path) -> Result<Option<Vec<u8>>, ()> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => fs::read(path).map(Some).map_err(|_| ()),
        Ok(_) => Err(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn expand_home_path(value: std::ffi::OsString) -> std::path::PathBuf {
    let path = std::path::PathBuf::from(value);
    if path == std::path::Path::new("~") {
        return std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or(path);
    }
    if let Ok(suffix) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return std::path::PathBuf::from(home).join(suffix);
        }
    }
    path
}

fn launch_background_state_path(runtime: &std::path::Path) -> std::path::PathBuf {
    launch_background_state_path_with(
        runtime,
        std::env::var_os(LAUNCH_BACKGROUND_STATE_FILE_ENV),
        std::env::var_os("HOME"),
    )
}

fn launch_background_state_path_with(
    runtime: &std::path::Path,
    configured: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> std::path::PathBuf {
    let selected =
        configured.unwrap_or_else(|| runtime.join("launch-background.enabled").into_os_string());
    let expanded = expand_launch_state_home(selected, home);
    if expanded.as_os_str().is_empty() {
        std::path::PathBuf::from(".")
    } else {
        expanded
    }
}

fn expand_launch_state_home(
    value: std::ffi::OsString,
    home: Option<std::ffi::OsString>,
) -> std::path::PathBuf {
    let raw = value.to_string_lossy();
    if !raw.starts_with('~') {
        return std::path::PathBuf::from(value);
    }
    let separator = raw[1..].find('/').map_or(raw.len(), |at| at + 1);
    let username = &raw[1..separator];
    let suffix = &raw[separator..];
    let base = if username.is_empty() {
        match home {
            Some(home) => Some(home.to_string_lossy().into_owned()),
            None => system_user_home(None),
        }
    } else {
        system_user_home(Some(username))
    };
    let Some(base) = base else {
        return std::path::PathBuf::from(value);
    };
    let expanded = format!("{}{}", base.trim_end_matches('/'), suffix);
    if expanded.is_empty() {
        std::path::PathBuf::from("/")
    } else {
        std::path::PathBuf::from(expanded)
    }
}

#[cfg(unix)]
fn system_user_home(username: Option<&str>) -> Option<String> {
    use std::ffi::{CStr, CString};

    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let status = unsafe {
        if let Some(username) = username {
            let username = CString::new(username).ok()?;
            libc::getpwnam_r(
                username.as_ptr(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        } else {
            libc::getpwuid_r(
                libc::getuid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        }
    };
    if status != 0 || result.is_null() {
        return None;
    }
    let entry = unsafe { entry.assume_init() };
    if entry.pw_dir.is_null() {
        return None;
    }
    Some(
        unsafe { CStr::from_ptr(entry.pw_dir) }
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(not(unix))]
fn system_user_home(_username: Option<&str>) -> Option<String> {
    None
}

fn current_client_home(app: &App, variable: &str, default_directory: &str) -> std::path::PathBuf {
    std::env::var_os(variable)
        .map(|value| value.to_string_lossy().trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(|value| expand_home_path(value.into()))
        .unwrap_or_else(|| app.home.join(default_directory))
}

fn provider_action_failure(error: &anyhow::Error) -> Failure {
    match error.to_string().as_str() {
        "A provider with this name already exists" => (
            "provider_name_duplicate",
            "A provider with this name already exists",
        ),
        "Following a rate needs one this account has not published" => (
            "follow_rate_unavailable",
            "Following a rate needs one this account has not published",
        ),
        "Relay API key does not match the provider Base URL" => (
            "domain_error",
            "Relay API key does not match the provider Base URL",
        ),
        "A provider's type is fixed; create a provider of the new type" => (
            "domain_error",
            "A provider's type is fixed; create a provider of the new type",
        ),
        "Only the service provider name and enabled state are editable" => (
            "domain_error",
            "Only the service provider name and enabled state are editable",
        ),
        "The selected provider account is unavailable" => (
            "domain_error",
            "The selected provider account is unavailable",
        ),
        "A relay provider endpoint is set by its station" => (
            "domain_error",
            "A relay provider endpoint is set by its station",
        ),
        "The staged API key is unavailable" => {
            ("domain_error", "The staged API key is unavailable")
        }
        "The staged API key has no value" => ("domain_error", "The staged API key has no value"),
        "An API key name is required" => ("domain_error", "An API key name is required"),
        "Relay import mode is invalid" => ("domain_error", "Relay import mode is invalid"),
        "Select at least one relay API resource" => {
            ("domain_error", "Select at least one relay API resource")
        }
        "Relay import source is invalid" => ("domain_error", "Relay import source is invalid"),
        "Relay dependency source is invalid" => {
            ("domain_error", "Relay dependency source is invalid")
        }
        "Relay model catalog is invalid" => ("domain_error", "Relay model catalog is invalid"),
        "Relay provider name is invalid" => ("domain_error", "Relay provider name is invalid"),
        "Order mode must be manual or relay_multiplier" => (
            "domain_error",
            "Order mode must be manual or relay_multiplier",
        ),
        "Manual route order is invalid" => ("domain_error", "Manual route order is invalid"),
        "Route order is invalid" => ("domain_error", "Route order is invalid"),
        "Account login is managed in Service Provider Management" => (
            "domain_error",
            "Account login is managed in Service Provider Management",
        ),
        "Login providers are managed in Service Provider Management" => (
            "domain_error",
            "Login providers are managed in Service Provider Management",
        ),
        "Service provider models must be objects" => {
            ("domain_error", "Service provider models must be objects")
        }
        "Service provider models must be a list" => {
            ("domain_error", "Service provider models must be a list")
        }
        "Service provider model credentials must use native secure input" => (
            "domain_error",
            "Service provider model credentials must use native secure input",
        ),
        "unknown provider" | "unknown route" | "unknown model" => (
            "domain_error",
            "The selected provider or model is unavailable",
        ),
        _ => ("domain_error", "Provider operation could not be completed"),
    }
}

fn pending_provider_token(action: &Value) -> Result<Option<String>, Failure> {
    let payload = &action["payload"];
    let provider = payload
        .get("provider")
        .filter(|value| value.is_object())
        .unwrap_or(payload);
    let Some(value) = provider
        .get("pending_api_key")
        .or_else(|| payload.get("pending_api_key"))
    else {
        return Ok(None);
    };
    let token = value
        .as_str()
        .map(str::trim)
        .filter(|token| !token.is_empty() && token.chars().count() <= 128)
        .ok_or(("domain_error", "The staged API key is unavailable"))?;
    Ok(Some(token.to_owned()))
}

fn is_runtime_secret_setting(key: &str) -> bool {
    matches!(
        key,
        crate::runtime::MASTER_KEY | crate::runtime::WEB_PASSWORD | crate::runtime::VISION_CONFIG
    )
}

pub(crate) fn normalize_action_name(value: &str) -> String {
    value
        .trim()
        .replace(['-', '.', '/'], "_")
        .to_ascii_lowercase()
}

// Shared by the public IPC validator and Core's direct/native entry point.
// Reject before any adapter can turn a dispatch into a background job or a
// cross-domain operation. Omitting the opt-in preserves the staging contract.
pub(crate) fn immediate_provider_dispatch(params: &Value) -> Result<bool, Failure> {
    match params.get("apply") {
        None => return Ok(false),
        Some(Value::Bool(true)) => {}
        Some(_) => return Err(BAD),
    }
    let action = &params["action"];
    let operation = normalize_action_name(action["type"].as_str().ok_or(BAD)?);
    if action["domain"] != "providers_models"
        || params["revision"].as_u64().is_none()
        || !IMMEDIATE_PROVIDER_ACTIONS.contains(&operation.as_str())
    {
        return Err(BAD);
    }
    Ok(true)
}

pub(crate) fn immediate_runtime_dispatch(params: &Value) -> bool {
    params["apply"] == true
        && params["revision"].is_u64()
        && params["action"]["domain"] == "runtime"
        && params["action"]["type"] == "set_setting"
}

fn canonical_domain_name(raw: &str) -> Option<&'static str> {
    Some(match raw {
        "providers-models" | "providers_models" => "providers_models",
        "codex-settings" | "codex_settings" | "codex" => "codex",
        "claude-settings" | "claude_settings" | "claude" => "claude",
        "antigravity" | "antigravity-settings" | "antigravity_settings" => "antigravity",
        "runtime-settings" | "runtime_settings" | "runtime" => "runtime",
        "webdav-settings" | "webdav_settings" | "webdav" => "webdav",
        "relay-accounts" | "relay_accounts" => "relay_accounts",
        "language" => "language",
        "logs" => "logs",
        "clients" => "clients",
        _ => return None,
    })
}

fn normalized_secret_key(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    let mut previous_lower_or_digit = false;
    for character in value.trim().chars() {
        if character == '-' {
            normalized.push('_');
            previous_lower_or_digit = false;
            continue;
        }
        if character.is_ascii_uppercase() && previous_lower_or_digit {
            normalized.push('_');
        }
        normalized.push(character.to_ascii_lowercase());
        previous_lower_or_digit = character.is_ascii_lowercase() || character.is_ascii_digit();
    }
    normalized
}

fn mapping_contains_key(value: &Value, forbidden: &[&str]) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            forbidden.contains(&normalized_secret_key(key).as_str())
                || mapping_contains_key(value, forbidden)
        }),
        Value::Array(items) => items
            .iter()
            .any(|value| mapping_contains_key(value, forbidden)),
        _ => false,
    }
}

fn reject_plaintext_secret_dispatch(action: &Value) -> Result<(), Failure> {
    let Some(action_type) = action.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    if action.get("domain").is_none_or(Value::is_null)
        && (action_type.starts_with("service.") || action_type == "model_list_plugin")
    {
        return Ok(());
    }
    let Some(domain) = action.get("domain").and_then(Value::as_str) else {
        return Err(DOMAIN_REQUIRED);
    };
    let domain = canonical_domain_name(domain.trim()).unwrap_or(domain.trim());
    let normalized = normalize_action_name(action_type);
    let payload = action.get("payload").unwrap_or(&Value::Null);
    match domain {
        "providers_models" => {
            if matches!(
                normalized.as_str(),
                "provider_clear_key" | "clear_provider_key" | "set_raw" | "setraw"
            ) {
                return Err(SECRET_REQUIRES_NATIVE);
            }
            if mapping_contains_key(payload, &["api_key", "api_keys"]) {
                return Err(SECRET_REQUIRES_NATIVE);
            }
        }
        "codex" => {
            if matches!(normalized.as_str(), "set_raw" | "setraw") {
                return Err(CODE_EDITOR_REQUIRED);
            }
            if mapping_contains_key(payload, &["api_key", "auth_text", "raw_json"]) {
                return Err(SECRET_REQUIRES_NATIVE);
            }
        }
        "claude" => {
            if matches!(normalized.as_str(), "set_raw" | "setraw") {
                return Err(CODE_EDITOR_REQUIRED);
            }
            if mapping_contains_key(
                payload,
                &[
                    "env",
                    "desktop_profile",
                    "auto_memory_directory",
                    "token",
                    "auth_token",
                    "anthropic_auth_token",
                    "anthropic_api_key",
                    "raw_json",
                ],
            ) {
                return Err(SECRET_REQUIRES_NATIVE);
            }
        }
        "webdav" => {
            if matches!(normalized.as_str(), "clear_password" | "clearpassword") {
                return Err(SECRET_REQUIRES_NATIVE);
            }
            if mapping_contains_key(payload, &["password"]) {
                return Err(SECRET_REQUIRES_NATIVE);
            }
        }
        "runtime" => {
            if matches!(normalized.as_str(), "set_raw" | "setraw") {
                return Err(SECRET_REQUIRES_NATIVE);
            }
            if payload
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(is_runtime_secret_setting)
            {
                return Err(SECRET_REQUIRES_NATIVE);
            }
            let values = payload.get("values").unwrap_or(payload);
            if values
                .as_object()
                .is_some_and(|values| values.keys().any(|key| is_runtime_secret_setting(key)))
            {
                return Err(SECRET_REQUIRES_NATIVE);
            }
        }
        _ => {}
    }
    Ok(())
}

fn provider_summary(detail: &Value) -> Value {
    let providers = detail["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.is_object())
        .enumerate()
        .map(|(index, item)| {
            let id = item["editor_id"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .or_else(|| item["name"].as_str())
                .or_else(|| item["display_name"].as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("provider-{}", index + 1));
            let display_name = item["display_name"]
                .as_str()
                .or_else(|| item["name"].as_str())
                .filter(|value| !value.is_empty())
                .unwrap_or(&id);
            let models: Vec<_> = item["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|model| model.is_object())
                .enumerate()
                .map(|(model_index, model)| {
                    let model_id = model["editor_id"]
                        .as_str()
                        .or_else(|| model["id"].as_str())
                        .or_else(|| model["deployment_id"].as_str())
                        .or_else(|| model["model_name"].as_str())
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("model-{}", model_index + 1));
                    let public_model = model["public_model"]
                        .as_str()
                        .or_else(|| model["model_name"].as_str())
                        .or_else(|| model["name"].as_str())
                        .or_else(|| model["display_name"].as_str())
                        .filter(|value| !value.is_empty())
                        .unwrap_or(&model_id);
                    let model_display_name = model["display_name"]
                        .as_str()
                        .or_else(|| model["name"].as_str())
                        .filter(|value| !value.is_empty())
                        .unwrap_or(public_model);
                    let upstream_model = model["upstream_model"]
                        .as_str()
                        .or_else(|| model["litellm_model"].as_str())
                        .unwrap_or_default();
                    let order = model["order"]
                        .as_i64()
                        .or_else(|| model["effective_order"].as_i64())
                        .unwrap_or_default();
                    json!({
                        "id": model_id,
                        "display_name": model_display_name,
                        "public_model": public_model,
                        "upstream_model": upstream_model,
                        "enabled": model.get("model_enabled").or_else(|| model.get("enabled"))
                            .is_none_or(|value| value != false),
                        "order": order,
                    })
                })
                .collect();
            let model_count = item["model_count"]
                .as_u64()
                .map_or(models.len(), |count| count as usize);
            let key_present = item["api_key_configured"] == true
                || item["api_key"]["present"] == true
                || item["api_key"]["configured"] == true;
            let mut summary = json!({
                "id": id,
                "display_name": display_name,
                "enabled": item["enabled"] != false,
                "model_count": model_count,
                "api_key": {"present": key_present},
                "endpoint": item["endpoint"]
                    .as_str()
                    .or_else(|| item["api_base"].as_str())
                    .unwrap_or_default(),
                "models": models,
            });
            for key in ["auth_kind", "auth_status", "auth_active"] {
                if item.get(key).is_some_and(|value| !value.is_null()) {
                    summary[key] = item[key].clone();
                }
            }
            if item["auth_observed"]
                .as_object()
                .is_some_and(|observed| !observed.is_empty())
            {
                summary["auth_observed"] = item["auth_observed"].clone();
            }
            if item["auth_observed_seconds_ago"].is_number() {
                summary["auth_observed_seconds_ago"] = item["auth_observed_seconds_ago"].clone();
            }
            summary
        })
        .collect::<Vec<_>>();
    json!({
        "providers": providers,
        "revision": detail["revision"].as_u64().unwrap_or_default(),
    })
}

fn snapshot_contract(mut snapshot: Value) -> Value {
    let language = snapshot["domains"]["language"]["choice"]
        .as_str()
        .filter(|choice| matches!(*choice, "system" | "en" | "zh-Hans"))
        .unwrap_or("system")
        .to_owned();
    let webdav = &snapshot["domains"]["webdav"];
    let webdav_configured = webdav.get("configured").map_or_else(
        || webdav["url"].as_str().is_some_and(|url| !url.is_empty()),
        |value| value == true,
    );
    let webdav_enabled = webdav
        .get("enabled")
        .map_or(webdav_configured, |value| value == true);
    let webdav_summary = json!({
        "enabled": webdav_enabled,
        "configured": webdav_configured,
        "last_probe": match webdav["last_probe"].as_str() {
            Some("ok") => "ok",
            Some("failed") => "failed",
            _ => "unknown",
        },
        "password": {"present": webdav["password"]["present"] == true
            || webdav["password_configured"] == true},
    });
    let domains = snapshot["domains"].take();
    let mut view = serde_json::Map::new();
    for key in [
        "protocol_version",
        "revision",
        "projected_revision",
        "core_instance_id",
        "service",
    ] {
        view.insert(key.to_owned(), snapshot[key].take());
    }
    view.insert(
        "providers_models".into(),
        provider_summary(&domains["providers_models"]),
    );
    for key in ["drafts", "disk"] {
        view.insert(key.to_owned(), snapshot[key].take());
    }
    view.insert("webdav".into(), webdav_summary);
    view.insert("logs".into(), snapshot["logs"].take());
    view.insert("language".into(), language.into());
    view.insert(
        "action_summaries".into(),
        snapshot["action_summaries"].take(),
    );
    view.insert("domains".into(), domains);
    Value::Object(view)
}

fn master_key_is_valid(key: &str) -> bool {
    let valid = !key.is_empty()
        && key.len() <= 256
        && key.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'_'
                        | b'~'
                        | b'+'
                        | b'/'
                        | b'='
                        | b':'
                        | b'@'
                        | b'!'
                        | b'*'
                        | b'('
                        | b')'
                        | b','
                        | b';'
                        | b'-'
                )
        });
    valid
        && serde_yaml::from_str::<Value>(&format!("master_key: {key}"))
            .ok()
            .and_then(|doc| doc["master_key"].as_str().map(str::to_owned))
            .is_some_and(|parsed| parsed == key)
}
impl Core {
    fn recover_after_poison(&mut self) {
        // A panic can land after mutating `rev` but before publishing the
        // matching head revision.  The original Python lock stays usable after
        // an exception, so restore the invariant instead of poisoning every
        // later Core snapshot and write.
        let revision = self.rev;
        self.set_revision(revision);
    }

    pub(crate) fn head_revision(&self) -> Arc<AtomicU64> {
        self.head_revision.clone()
    }

    fn set_revision(&mut self, revision: u64) {
        self.rev = revision;
        self.head_revision.store(revision, Ordering::Release);
    }

    pub(crate) fn refresh_codex_managed_catalog(&mut self, app: &App) -> Result<bool, Failure> {
        let before = self.disk_identity(app, "codex");
        if self.clients.refresh_codex_managed_catalog(app, self.rev)? {
            if self.disk_identity(app, "codex") != before {
                self.reset_disk_baseline(app, "codex");
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn refresh_claude_model_picker(&mut self, app: &App) -> Result<bool, Failure> {
        let before = self.disk_identity(app, "claude");
        if self.clients.refresh_claude_model_picker(app, self.rev)? {
            self.set_revision(self.rev.saturating_add(1));
            if self.disk_identity(app, "claude") != before {
                self.reset_disk_baseline(app, "claude");
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn refresh_antigravity_gateway_default(
        &mut self,
        app: &App,
    ) -> Result<bool, Failure> {
        let before = self.disk_identity(app, "antigravity");
        if self
            .clients
            .refresh_antigravity_gateway_default(app, self.rev)?
        {
            self.advance_projection_revision();
            if self.disk_identity(app, "antigravity") != before {
                self.reset_disk_baseline(app, "antigravity");
            }
            let _ = self.persist_metadata(app);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn reconcile_codex_image_context_mcp(&mut self, app: &App) -> Result<bool, Failure> {
        let before = self.disk_identity(app, "codex");
        if self
            .clients
            .sync_codex_image_context_mcp(app, self.rev.saturating_add(1))?
        {
            self.advance_projection_revision();
            if self.disk_identity(app, "codex") != before {
                self.reset_disk_baseline(app, "codex");
            }
            let _ = self.persist_metadata(app);
            app.activity.publish(self.rev, "codex.image_context");
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn new(original: String, disabled: Option<String>) -> Self {
        Self {
            rev: 0,
            settings_revision: 0,
            relay: Default::default(),
            clients: Default::default(),
            dav: None,
            runtime_draft: None,
            language_draft: None,
            packages: Default::default(),
            base: 0,
            instance: token(),
            original,
            disabled,
            staged_disabled: None,
            draft: None,
            master_key_draft: None,
            master_key_base: None,
            webdav_editors: Default::default(),
            probe_overlay: Default::default(),
            probe_seq: 0,
            pending_probes: Default::default(),
            action_summaries: Default::default(),
            pending_provider_keys: Default::default(),
            listing_windows: Default::default(),
            listing_lanes: Default::default(),
            disk: Default::default(),
            runtime_disk: Default::default(),
            service_intent: "running".into(),
            metadata_loaded: false,
            head_revision: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn initialize_disk_state(&mut self, app: &App) {
        self.load_metadata(app);
        self.clients.initialize(app);
        for domain in CONFIG_DOMAINS {
            self.reset_disk_baseline(app, domain);
        }
    }

    fn reset_disk_baseline(&mut self, app: &App, domain: &str) {
        if !CONFIG_DOMAINS.contains(&domain) {
            return;
        }
        if domain == "runtime" {
            self.refresh_runtime_disk_baseline(app);
        }
        let identity = self.disk_identity(app, domain);
        self.disk
            .records
            .entry(domain.to_owned())
            .or_default()
            .accept_baseline(identity);
    }

    fn load_metadata(&mut self, app: &App) {
        let marker_stopped = app.runtime.join("service-stopped").is_file();
        let metadata_path = app.admin.core_state_path();
        let metadata_is_regular = fs::symlink_metadata(metadata_path)
            .is_ok_and(|details| details.is_file() && details.len() <= 16 * 1024 * 1024);
        if metadata_is_regular
            && let Ok(raw) = fs::read_to_string(metadata_path)
            && let Ok(value) = serde_json::from_str::<Value>(&raw)
            && value["version"] == 1
            && let Some(revision) = value["revision"].as_u64()
        {
            let restored = revision.max(self.rev);
            self.set_revision(restored);
            self.settings_revision = restored;
            self.base = restored;
            if let Some(intent) = value["service_intent"].as_str()
                && matches!(intent, "running" | "stopped")
            {
                self.service_intent = intent.to_owned();
            }
        }
        if marker_stopped {
            self.service_intent = "stopped".into();
        }
        self.metadata_loaded = true;
        if self.service_intent == "stopped" {
            app.gateway_running
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn service_intent_is_stopped(&self) -> bool {
        self.service_intent == "stopped"
    }

    fn metadata_document(&self, app: &App, stopped_by: Option<&str>) -> Value {
        let state = app.service.state(app);
        let mut service = json!({
            "state": state,
            "auto_start_state": if app.runtime.join("autostart.enabled").is_file() { "enabled" } else { "disabled" },
            "launch_background_state": if launch_background_state_path(&app.runtime).is_file() { "enabled" } else { "disabled" },
            "auto_update_enabled": !app.runtime.join("auto-update.disabled").is_file(),
        });
        if state == "running" {
            service["pid"] = std::process::id().into();
            service["port"] = app.service.port().into();
        } else if let Some(port) = app.service.port_conflict() {
            service["port_conflict"] = json!({"port": port});
        }
        if state != "running"
            && let Some(detail) = app
                .start_failure
                .lock()
                .ok()
                .and_then(|value| value.clone())
        {
            service["detail"] = detail.into();
        }
        let mut document = json!({
            "version": 1,
            "revision": self.rev,
            "service": service,
            "service_intent": self.service_intent,
        });
        if let Some(actor) = stopped_by {
            document["stopped_by"] = actor.into();
        }
        document
    }

    pub(crate) fn persist_metadata(&mut self, app: &App) -> Result<(), Failure> {
        if !self.metadata_loaded {
            return Ok(());
        }
        let document = self.metadata_document(app, None);
        save(app.admin.core_state_path(), &document.to_string())
            .map_err(|_| ("state_unavailable", "Cannot save Core state"))
    }

    pub(crate) fn persist_shutdown_metadata(app: &App, stopped_by: &str) {
        let Ok(core) = app.core.try_lock() else {
            return;
        };
        if !core.metadata_loaded {
            return;
        }
        let document = core.metadata_document(app, Some(stopped_by));
        let _ = save(app.admin.core_state_path(), &document.to_string());
    }

    fn refresh_runtime_disk_baseline(&mut self, app: &App) {
        let Ok(settings) = regular_file_bytes(app.settings.path()) else {
            return;
        };
        if let Some(path) = crate::config::host_key_path() {
            let Ok(Some(key)) = crate::config::host_key() else {
                return;
            };
            let Ok(master_file) = regular_file_bytes(&path) else {
                return;
            };
            self.runtime_disk = RuntimeDiskBaseline {
                settings,
                master_file,
                key,
                host_path: Some(path),
            };
            return;
        }
        let Ok(master_file) = regular_file_bytes(&app.file) else {
            return;
        };
        let text = String::from_utf8_lossy(master_file.as_deref().unwrap_or(&[]));
        let key = serde_yaml::from_str::<Value>(&text)
            .ok()
            .and_then(|doc| crate::config::document_master_key(&doc).ok())
            .unwrap_or_else(|| crate::config::DEFAULT_MASTER_KEY.to_owned());
        self.runtime_disk = RuntimeDiskBaseline {
            settings,
            master_file,
            key,
            host_path: None,
        };
    }

    pub(crate) fn reset_disk_domains(&mut self, app: &App, domains: &[&str]) {
        for domain in domains {
            self.reset_disk_baseline(app, domain);
        }
    }

    fn webdav_settings_path(app: &App) -> std::path::PathBuf {
        std::env::var_os("LITELLM_WEBDAV_SYNC_SETTINGS")
            .map(expand_home_path)
            .unwrap_or_else(|| {
                app.runtime
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join("webdav-sync.json")
            })
    }

    fn webdav_enabled_path(app: &App) -> std::path::PathBuf {
        std::env::var_os("LITELLM_WEBDAV_SYNC_ENABLED_FILE")
            .filter(|value| !value.is_empty())
            .map(expand_home_path)
            .unwrap_or_else(|| app.runtime.join("webdav-sync.enabled"))
    }

    fn disk_probe(&self, app: &App, domain: &str, baseline: Option<&str>) -> Option<DiskProbe> {
        if matches!(domain, "codex" | "claude" | "antigravity" | "clients") {
            let (identity, changed) =
                crate::clients::probe_disk(app, &self.clients, domain, baseline)?;
            return Some(DiskProbe { identity, changed });
        }
        let mut hasher = Sha256::new();
        hasher.update(domain.as_bytes());
        hasher.update([0]);
        let mut explicit_changed = None;
        match domain {
            "providers_models" => {
                let config = follow_file_bytes(&app.file).ok()?;
                let disabled =
                    follow_file_bytes(&app.file.with_extension("disabled-models.yaml")).ok()?;
                update_bytes_identity(&mut hasher, b"config", config.as_deref());
                update_bytes_identity(&mut hasher, b"disabled", disabled.as_deref());
            }
            "runtime" => {
                let settings = regular_file_bytes(app.settings.path()).ok()?;
                update_bytes_identity(&mut hasher, b"settings", settings.as_deref());
                hasher.update(b"master-key\0");
                hasher.update(self.runtime_disk.key.as_bytes());
                if baseline.is_some() {
                    let settings_changed = settings != self.runtime_disk.settings;
                    let key_moved = if let Some(path) = &self.runtime_disk.host_path {
                        let bytes = regular_file_bytes(path).ok()?;
                        let text = String::from_utf8_lossy(bytes.as_deref().unwrap_or(&[]));
                        text.trim() != self.runtime_disk.key
                    } else {
                        let current = regular_file_bytes(&app.file).ok()?;
                        if current == self.runtime_disk.master_file {
                            false
                        } else if current.is_none() {
                            true
                        } else {
                            let text = String::from_utf8_lossy(current.as_deref().unwrap_or(&[]));
                            let key = serde_yaml::from_str::<Value>(&text)
                                .ok()
                                .and_then(|doc| crate::config::document_master_key(&doc).ok())
                                .unwrap_or_else(|| crate::config::DEFAULT_MASTER_KEY.to_owned());
                            key != self.runtime_disk.key
                        }
                    };
                    explicit_changed = Some(settings_changed || key_moved);
                }
            }
            "webdav" => {
                let settings = regular_file_bytes(&Self::webdav_settings_path(app)).ok()?;
                update_bytes_identity(&mut hasher, b"settings", settings.as_deref());
                let enabled = match fs::symlink_metadata(Self::webdav_enabled_path(app)) {
                    Ok(meta) if meta.is_file() => true,
                    Ok(_) => return None,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                    Err(_) => return None,
                };
                hasher.update(if enabled {
                    b"enabled\x01"
                } else {
                    b"enabled\0"
                });
            }
            "relay_accounts" => {
                let relay =
                    regular_file_bytes(&crate::relay::data_path(&app.file, "relay-accounts.json"))
                        .ok()?;
                update_bytes_identity(&mut hasher, b"relay", relay.as_deref());
            }
            // The original language and logs domains expose no external-disk
            // detector.  Their markers stay at their initial generation zero.
            "language" | "logs" | _ => return None,
        }
        let identity = format!("{:x}", hasher.finalize());
        let changed = explicit_changed.unwrap_or(baseline != Some(identity.as_str()));
        Some(DiskProbe { identity, changed })
    }

    fn disk_identity(&self, app: &App, domain: &str) -> Option<String> {
        self.disk_probe(app, domain, None)
            .map(|probe| probe.identity)
    }

    fn domain_dirty(&self, domain: &str) -> bool {
        match domain {
            "providers_models" => self.draft.is_some() || self.staged_disabled.is_some(),
            "runtime" => {
                self.runtime_draft
                    .as_ref()
                    .is_some_and(crate::runtime::Draft::dirty)
                    || self.master_key_dirty()
            }
            "webdav" => self.dav.is_some(),
            "language" => self
                .language_draft
                .as_ref()
                .is_some_and(crate::language::Draft::dirty),
            "codex" | "claude" | "antigravity" | "clients" => self.clients.dirty(domain),
            "relay_accounts" => self.relay.dirty(),
            _ => false,
        }
    }

    fn reload_runtime_disk_state(&mut self, app: &App) -> Result<(), Failure> {
        let key = if let Some(host) = crate::config::host_key().map_err(|_| INVALID)? {
            host
        } else {
            let bytes = regular_file_bytes(&app.file).map_err(|_| INVALID)?;
            let text = String::from_utf8_lossy(bytes.as_deref().unwrap_or(&[]));
            Self::master_key_from_text(&text)
        };
        app.settings.reload()?;
        self.runtime_draft = None;
        self.master_key_draft = None;
        self.master_key_base = Some(key);
        self.refresh_runtime_disk_baseline(app);
        Ok(())
    }

    fn reload_disk_domain(&mut self, app: &App, domain: &str) -> Result<bool, Failure> {
        match domain {
            "providers_models" => {
                self.reload_service_config(app)?;
                Ok(true)
            }
            "runtime" => {
                self.reload_runtime_disk_state(app)?;
                Ok(false)
            }
            "webdav" => {
                crate::webdav::Draft::load(&app.runtime, self.rev).map_err(|_| INVALID)?;
                self.dav = None;
                Ok(false)
            }
            "language" => Err(("invalid_domain", "Unknown configuration domain")),
            "codex" | "claude" | "antigravity" | "clients" => {
                crate::clients::adopt_external(
                    &mut self.clients,
                    app,
                    domain,
                    self.rev.saturating_add(1),
                )?;
                Ok(false)
            }
            "relay_accounts" => {
                let mut relay = crate::relay::Relay::default();
                relay.recover(&app.file)?;
                self.relay = relay;
                Ok(false)
            }
            "logs" => Err(("invalid_domain", "Unknown configuration domain")),
            _ => Err(("invalid_domain", "Unknown configuration domain")),
        }
    }

    fn observe_external_disk_state(&mut self, app: &App, domains: Option<&[&str]>) -> (bool, bool) {
        let names: Vec<String> = match domains {
            Some(items) => {
                let mut unique = Vec::new();
                for item in items {
                    if CONFIG_DOMAINS.contains(item) && !unique.iter().any(|name| name == item) {
                        unique.push((*item).to_owned());
                    }
                }
                unique
            }
            None => CONFIG_DOMAINS
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        };
        let mut reloaded = false;
        let mut failed = false;
        for name in names {
            let baseline = self
                .disk
                .records
                .get(&name)
                .and_then(|record| record.baseline.clone());
            let Some(probe) = self.disk_probe(app, &name, baseline.as_deref()) else {
                continue;
            };
            let dirty = self.domain_dirty(&name);
            let observation = self.disk.records.entry(name.clone()).or_default().observe(
                probe.identity.clone(),
                probe.changed,
                dirty,
            );
            if observation != DiskObservation::Reload {
                continue;
            }
            match self.reload_disk_domain(app, &name) {
                Ok(revision_advanced) => {
                    if !revision_advanced {
                        self.advance_settings_revision(1);
                    }
                    let baseline_identity = self
                        .disk_identity(app, &name)
                        .unwrap_or_else(|| probe.identity.clone());
                    self.disk
                        .records
                        .get_mut(&name)
                        .expect("observed disk domain")
                        .finish_reload(baseline_identity);
                    reloaded = true;
                }
                Err(_) => failed = true,
            }
        }
        (reloaded, failed)
    }

    pub(crate) fn refresh_external_disk_state(
        &mut self,
        app: &App,
        domains: Option<&[&str]>,
    ) -> bool {
        self.observe_external_disk_state(app, domains).0
    }

    pub(crate) fn refresh_external_disk_state_checked(
        &mut self,
        app: &App,
        domains: Option<&[&str]>,
    ) -> Result<bool, Failure> {
        let (reloaded, failed) = self.observe_external_disk_state(app, domains);
        let blocked = domains.is_some_and(|domains| self.external_reload_blocked_for(domains));
        if failed && !blocked {
            Err(("invalid_config", "Configuration validation failed"))
        } else {
            Ok(reloaded)
        }
    }

    pub(crate) fn external_reload_blocked_for(&self, domains: &[&str]) -> bool {
        domains.iter().any(|domain| self.domain_dirty(domain))
    }

    fn disk_json(&self, domains: Option<&[String]>) -> Value {
        let mut map = serde_json::Map::new();
        let names: Vec<&str> = domains.map_or_else(
            || CONFIG_DOMAINS.to_vec(),
            |items| items.iter().map(String::as_str).collect(),
        );
        for name in names {
            let record = self.disk.records.get(name).cloned().unwrap_or_default();
            map.insert(name.to_owned(), record.as_json());
        }
        Value::Object(map)
    }

    fn requested_domains(p: &Value) -> Result<Vec<String>, Failure> {
        let items = p["domains"]
            .as_array()
            .ok_or(("invalid_domain", "The requested domains are invalid"))?;
        if items.is_empty() {
            return Err((
                "invalid_domain",
                "At least one configuration domain is required",
            ));
        }
        let mut requested = Vec::new();
        for item in items {
            let raw = item
                .as_str()
                .ok_or(("invalid_domain", "The requested domains are invalid"))?;
            let name = Self::canonical_domain(raw.trim()).unwrap_or_default();
            if name.is_empty() {
                return Err(("invalid_domain", "Unknown configuration domain"));
            }
            if !requested.iter().any(|existing| existing == name) {
                requested.push(name.to_owned());
            }
        }
        Ok(requested)
    }

    fn canonical_domain(raw: &str) -> Option<&'static str> {
        Some(match raw {
            "providers-models" | "providers_models" => "providers_models",
            "codex-settings" | "codex_settings" | "codex" => "codex",
            "claude-settings" | "claude_settings" | "claude" => "claude",
            "antigravity" | "antigravity-settings" | "antigravity_settings" => "antigravity",
            "runtime-settings" | "runtime_settings" | "runtime" => "runtime",
            "webdav-settings" | "webdav_settings" | "webdav" => "webdav",
            "relay-accounts" | "relay_accounts" => "relay_accounts",
            "language" => "language",
            "logs" => "logs",
            "clients" => "clients",
            _ => return None,
        })
    }

    fn apply_domains(p: &Value) -> Result<Vec<String>, Failure> {
        if let Some(raw) = p.get("domain").and_then(Value::as_str) {
            return Self::canonical_domain(raw.trim())
                .map(|name| vec![name.to_owned()])
                .ok_or(("invalid_domain", "Unknown configuration domain"));
        }
        Self::requested_domains(p)
    }

    fn confirmation_codes(p: &Value) -> Vec<&str> {
        match p.get("confirmation") {
            Some(Value::String(code)) => vec![code.as_str()],
            Some(Value::Array(codes)) => codes.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        }
    }

    fn confirm_external_overwrites(
        &mut self,
        app: &App,
        p: &Value,
        domains: &[String],
    ) -> Result<(), Failure> {
        let supplied = Self::confirmation_codes(p);
        for name in domains {
            if name != "runtime" {
                continue;
            }
            if !self
                .disk
                .records
                .get(name)
                .is_some_and(|record| record.changed)
            {
                continue;
            }
            if !self
                .runtime_draft
                .as_ref()
                .is_some_and(crate::runtime::Draft::dirty)
            {
                continue;
            }
            let code = format!("overwrite_external_{name}");
            if !supplied.iter().any(|value| *value == code) {
                return Err((
                    "confirmation_required",
                    "Explicit confirmation is required for this change",
                ));
            }
            self.runtime_draft
                .as_mut()
                .expect("dirty runtime draft")
                .rebase_external(app.settings.path())?;
            self.disk
                .records
                .get_mut("runtime")
                .expect("runtime disk record")
                .confirm_overwrite();
        }
        Ok(())
    }

    pub(crate) fn record_action_summary(&mut self, domain: &str, summary: Value) {
        if summary.is_object() {
            self.action_summaries
                .insert(domain.to_owned(), json!({"operation_summary": summary}));
        }
    }
    pub(crate) fn record_action_entry(&mut self, domain: &str, entry: Value) {
        if entry.is_object() {
            self.action_summaries.insert(domain.to_owned(), entry);
        }
    }
    pub(crate) fn advance_projection_revision(&mut self) -> u64 {
        self.set_revision(self.rev.saturating_add(1));
        self.rev
    }
    pub(crate) fn advance_settings_revision(&mut self, amount: u64) -> u64 {
        self.set_revision(self.rev.saturating_add(amount));
        self.settings_revision = self.rev;
        self.rev
    }
    pub(crate) fn revision_is_current(&self, revision: &Value) -> bool {
        revision_covers(revision.as_u64(), self.rev, self.settings_revision)
    }

    fn model_list_plugin_target(action: &Value) -> Result<(String, String), Failure> {
        let payload = &action["payload"];
        let host = payload["host"].as_str().ok_or(BAD)?;
        let operation = payload["operation"].as_str().ok_or(BAD)?;
        Ok((host.to_owned(), operation.to_owned()))
    }

    pub(crate) fn prepare_model_list_plugin(
        &self,
        params: &Value,
    ) -> Result<(String, String), Failure> {
        reject_plaintext_secret_dispatch(&params["action"])?;
        if let Some(revision) = params.get("revision")
            && !self.revision_is_current(revision)
        {
            return Err(CONFLICT);
        }
        Self::model_list_plugin_target(&params["action"])
    }

    fn finish_model_list_plugin(&mut self, app: &App, host: &str, summary: Value) -> Value {
        if host == "claude"
            && self
                .clients
                .adopt_plugin_document_write(app)
                .unwrap_or(false)
        {
            self.advance_projection_revision();
            self.reset_disk_baseline(app, "claude");
            app.activity.publish(self.rev, "dispatch");
        }
        json!({"revision":self.rev,"action_summary":summary})
    }

    pub(crate) fn complete_model_list_plugin(
        &mut self,
        app: &App,
        host: &str,
        summary: Value,
    ) -> Result<Value, Failure> {
        let before = self.rev;
        let result = self.finish_model_list_plugin(app, host, summary);
        if self.rev != before {
            self.persist_metadata(app)?;
        }
        Ok(result)
    }

    pub(crate) fn validate_api_key_name(value: &str) -> Result<String, Failure> {
        let name = value.trim();
        if name.is_empty()
            || name.len() > 128
            || name.contains(API_KEY_TARGET_SEPARATOR)
            || name.contains(['\0', '\r', '\n'])
        {
            return Err(("domain_error", "An API key name is required"));
        }
        Ok(name.to_owned())
    }
    pub(crate) fn pending_secret_target(
        target: &str,
    ) -> Result<Option<(String, Option<String>)>, Failure> {
        let (provider_id, key_name) = target
            .split_once(API_KEY_TARGET_SEPARATOR)
            .map_or((target, None), |(provider, name)| {
                (provider, (!name.is_empty()).then_some(name))
            });
        let Some(raw_token) = provider_id.strip_prefix(WIZARD_KEY_TARGET_PREFIX) else {
            return Ok(None);
        };
        let token = raw_token.trim();
        if token.is_empty() || token.chars().count() > 128 {
            return Err(SECRET_INVALID);
        }
        let key_name = key_name
            .map(Self::validate_api_key_name)
            .transpose()
            .map_err(|_| SECRET_INVALID)?;
        Ok(Some((token.to_owned(), key_name)))
    }
    pub(crate) fn stage_pending_provider_key(
        &mut self,
        app: &App,
        session: &str,
        token: &str,
        key_name: Option<&str>,
        value: &str,
    ) -> Result<bool, Failure> {
        let key_name = key_name
            .map(Self::validate_api_key_name)
            .transpose()?
            .unwrap_or_default();
        self.expire_pending_provider_keys();
        let expires_at = std::time::Instant::now() + PENDING_PROVIDER_KEY_TTL;
        if let Some(staged) = self
            .pending_provider_keys
            .iter_mut()
            .find(|staged| staged.token == token)
        {
            // Capabilities can predate another session claiming this token.
            // Recheck ownership at staging, not only at capability issuance.
            if staged.session != session {
                return Err(SECRET_INVALID);
            }
            staged.expires_at = expires_at;
            if let Some((_, existing)) =
                staged.values.iter_mut().find(|(name, _)| name == &key_name)
            {
                *existing = value.to_owned();
            } else {
                staged.values.push((key_name, value.to_owned()));
            }
        } else {
            self.pending_provider_keys.push(PendingProviderKey {
                token: token.to_owned(),
                session: session.to_owned(),
                values: vec![(key_name, value.to_owned())],
                expires_at,
            });
        }
        while self
            .pending_provider_keys
            .iter()
            .filter(|pending| pending.session == session)
            .count()
            > MAX_PENDING_PROVIDER_KEYS
        {
            let oldest = self
                .pending_provider_keys
                .iter()
                .position(|pending| pending.session == session)
                .expect("owned pending credential");
            self.pending_provider_keys.remove(oldest);
        }
        self.advance_settings_revision(1);
        app.activity.publish(self.rev, "provider.secret");
        Ok(!value.trim().is_empty())
    }
    pub(crate) fn pending_provider_credential(
        &self,
        session: &str,
        token: &str,
        key_name: Option<&str>,
    ) -> Result<Option<String>, Failure> {
        let key_name = key_name.map(Self::validate_api_key_name).transpose()?;
        let Some(pending) = self.pending_provider_key(session, token)? else {
            return Ok(None);
        };
        let staged = &pending.values;
        let mut value = key_name.as_ref().and_then(|name| {
            staged
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, value)| value.clone())
        });
        if value.is_none() {
            value = staged
                .iter()
                .find(|(_, value)| !value.trim().is_empty())
                .map(|(_, value)| value.clone());
        }
        Ok(value.filter(|value| !value.trim().is_empty()))
    }
    fn pending_provider_key(
        &self,
        session: &str,
        token: &str,
    ) -> Result<Option<&PendingProviderKey>, Failure> {
        let pending = self.pending_provider_keys.iter().find(|pending| {
            pending.token == token && pending.expires_at > std::time::Instant::now()
        });
        if pending.is_some_and(|pending| pending.session != session) {
            return Err(SECRET_INVALID);
        }
        Ok(pending)
    }
    fn expire_pending_provider_keys(&mut self) {
        let now = std::time::Instant::now();
        self.pending_provider_keys
            .retain(|pending| pending.expires_at > now);
    }
    pub(crate) fn pending_provider_create_value(
        &self,
        session: &str,
        token: &str,
    ) -> Result<Option<String>, Failure> {
        Ok(self
            .pending_provider_key(session, token)?
            .and_then(|pending| pending.values.first().map(|(_, value)| value.clone())))
    }
    pub(crate) fn consume_pending_provider_key(&mut self, session: &str, token: &str) {
        self.pending_provider_keys
            .retain(|pending| pending.token != token || pending.session != session);
    }
    pub(crate) fn discard_pending_provider_key(
        &mut self,
        session: &str,
        token: &str,
    ) -> Result<bool, Failure> {
        self.expire_pending_provider_keys();
        self.pending_provider_key(session, token)?;
        let before = self.pending_provider_keys.len();
        self.consume_pending_provider_key(session, token);
        Ok(self.pending_provider_keys.len() != before)
    }
    fn clear_pending_provider_keys(&mut self, session: &str) {
        self.pending_provider_keys
            .retain(|pending| pending.session != session);
    }
    pub(crate) fn remember_listing_windows(
        &mut self,
        provider_id: &str,
        windows: std::collections::BTreeMap<String, u64>,
    ) -> bool {
        if windows.is_empty() || self.listing_windows.get(provider_id) == Some(&windows) {
            return false;
        }
        self.listing_windows.insert(provider_id.to_owned(), windows);
        true
    }
    pub(crate) fn remember_listing_lanes(
        &mut self,
        provider_id: &str,
        lanes: std::collections::BTreeMap<String, String>,
    ) -> bool {
        if lanes.is_empty() || self.listing_lanes.get(provider_id) == Some(&lanes) {
            return false;
        }
        self.listing_lanes.insert(provider_id.to_owned(), lanes);
        true
    }
    pub(crate) fn discard_session(&mut self, session: &str) {
        self.clear_pending_provider_keys(session);
        self.clients.discard_session(session);
        self.webdav_editors
            .retain(|_, editor| editor.session != session);
    }
    fn register_webdav_editor(&mut self, session: &str) -> String {
        let now = std::time::Instant::now();
        self.webdav_editors
            .retain(|_, editor| editor.expires_at > now);
        let owned: Vec<_> = self
            .webdav_editors
            .iter()
            .filter(|(_, editor)| editor.session == session)
            .map(|(token, editor)| (token.clone(), editor.expires_at))
            .collect();
        if owned.len() >= MAX_EDITOR_CAPABILITIES
            && let Some((oldest, _)) = owned.into_iter().min_by_key(|(_, expiry)| *expiry)
        {
            self.webdav_editors.remove(&oldest);
        }
        let token = token();
        self.webdav_editors.insert(
            token.clone(),
            WebDavEditor {
                session: session.to_owned(),
                expires_at: now + EDITOR_CAPABILITY_TTL,
            },
        );
        token
    }
    pub fn sync_ready(&self, path: &std::path::Path) -> bool {
        !self.relay.dirty() && self.provider_ready(path)
    }
    pub(crate) fn provider_ready(&self, path: &std::path::Path) -> bool {
        self.draft.is_none()
            && self.staged_disabled.is_none()
            && read_disabled(path).is_ok_and(|v| v == self.disabled)
            && fs::read_to_string(path).is_ok_and(|s| s == self.original)
    }
    pub(crate) fn provider_relay_related(&self) -> bool {
        [
            self.projected().ok(),
            Config::parse(&self.original).ok().map(|c| c.doc),
        ]
        .into_iter()
        .flatten()
        .any(|doc| {
            doc["providers"]
                .as_object()
                .into_iter()
                .flat_map(|providers| providers.values())
                .any(|provider| {
                    provider["x-young-router-relay-keys"]["slots"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|slot| slot["source"]["kind"] == "relay")
                        || provider["api_keys"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|key| key["source"]["kind"] == "relay")
                })
        })
    }
    pub(crate) fn validate_provider_commit(&self, app: &App) -> Result<(), Failure> {
        Config::parse(&self.source()).map_err(|_| INVALID)?;
        if fs::read_to_string(&app.file).map_err(|_| IO)? != self.original
            || read_disabled(&app.file)? != self.disabled
        {
            return Err(CONFLICT);
        }
        Ok(())
    }
    fn materialize_provider_relay_keys(
        &mut self,
        app: &App,
        require_all: bool,
    ) -> Result<(), Failure> {
        let source = self.source();
        let mut doc: Value = serde_yaml::from_str(&source).map_err(|_| INVALID)?;
        let credentials = self
            .relay
            .materialization_credentials(&app.file)
            .map_err(|_| {
                (
                    "relay_binding_failed",
                    "A linked relay binding could not be resolved",
                )
            })?;
        let count = providers::materialize_relay_bindings(&mut doc, &credentials, require_all)
            .map_err(|_| {
                (
                    "relay_binding_failed",
                    "A linked relay binding could not be resolved",
                )
            })?;
        if count > 0 {
            let (raw, disabled) = self.render_projected(doc)?;
            self.draft = (raw != self.original).then_some(raw);
            self.staged_disabled = (disabled != self.disabled).then_some(disabled);
        }
        Ok(())
    }
    pub(crate) fn commit_provider_draft(&mut self, app: &App) -> Result<(), Failure> {
        self.commit_provider_draft_with_materialization(app, false)
    }
    fn commit_provider_draft_with_materialization(
        &mut self,
        app: &App,
        require_all: bool,
    ) -> Result<(), Failure> {
        self.materialize_provider_relay_keys(app, require_all)?;
        let source = self.source();
        app.ensure_managed_workers_for_text(&source);
        let cfg = match Config::parse(&source) {
            Ok(config) => config,
            Err(_) => {
                self.restore_committed_workers(app);
                return Err(INVALID);
            }
        };
        let provider_metadata_normalized = cfg.provider_metadata_normalized;
        if fs::read_to_string(&app.file).map_err(|_| IO)? != self.original
            || read_disabled(&app.file)? != self.disabled
        {
            self.restore_committed_workers(app);
            return Err(CONFLICT);
        }
        let dirty = self.draft.is_some() || self.staged_disabled.is_some();
        if dirty {
            let side = app.file.with_extension("disabled-models.yaml");
            if let Some(value) = &self.staged_disabled {
                write_disabled(&side, value.as_deref())?;
            }
            if let Some(raw) = &self.draft
                && save(&app.file, raw).is_err()
            {
                if self.staged_disabled.is_some() {
                    write_disabled(&side, self.disabled.as_deref())?;
                }
                self.restore_committed_workers(app);
                return Err(IO);
            }
            if let Some(raw) = self.draft.take() {
                self.original = raw;
            }
            if let Some(value) = self.staged_disabled.take() {
                self.disabled = value;
            }
            self.invalidate_probes(&cfg);
            self.publish_keep_probes(app, cfg);
        } else if provider_metadata_normalized {
            let raw = serde_yaml::to_string(&cfg.doc).map_err(|_| INVALID)?;
            if save(&app.file, &raw).is_err() {
                self.restore_committed_workers(app);
                return Err(IO);
            }
            self.original = raw;
            self.invalidate_probes(&cfg);
            self.publish_keep_probes(app, cfg);
        }
        Ok(())
    }
    fn require_clean_provider_edit(&self) -> Result<(), Failure> {
        // Unbound wizard credentials are expiring input, not an applicable
        // provider draft. Only actual document changes block an immediate edit.
        if self.domain_dirty("providers_models") {
            return Err(UNAPPLIED_PROVIDER_CHANGES);
        }
        Ok(())
    }

    pub(crate) fn committed_providers(&self) -> Result<Value, Failure> {
        Self::project_document(&self.original, self.disabled.as_deref())
    }

    // Only the selected edit is committed. Other sessions' drafts stay separate.
    fn dispatch_provider_immediately(
        &mut self,
        app: &App,
        session: &str,
        action: &Value,
    ) -> Result<Value, Failure> {
        self.validate_provider_commit(app)?;
        let operation = normalize_action_name(action["type"].as_str().ok_or(BAD)?);
        let mut action = action.clone();
        action["type"] = if operation == "delete_models" {
            "model_delete_many".into()
        } else {
            operation.clone().into()
        };
        let before = self.committed_providers()?;
        if action["type"] == "model_delete_many" {
            self.require_clean_provider_edit()?;
        }
        if action["type"] == "model_add_many"
            && action["payload"]["models"]
                .as_array()
                .is_none_or(Vec::is_empty)
        {
            return Err(BAD);
        }
        let mut doc = before.clone();
        self.resolve_relay_selection(app, &operation, &mut action)?;
        if operation == "provider_add" && !action["payload"]["provider"].is_object() {
            return Err(BAD);
        }
        let (pending_token, credential) = self.provider_create_key(session, &operation, &action)?;
        let mut relay_edit = None;
        let mut summary = if matches!(
            operation.as_str(),
            "provider_relay_station_update" | "provider_relay_account_remove"
        ) {
            relay_edit = Some(self.relay.provider_edit(
                &app.file,
                &mut doc,
                &operation,
                &action["payload"],
            )?);
            json!({"operation": operation})
        } else {
            providers::dispatch(&mut doc, &action, credential.as_deref())
                .map_err(|error| provider_action_failure(&error))?
        };
        let deleting = matches!(
            operation.as_str(),
            "provider_delete"
                | "delete_provider"
                | "service_provider_delete"
                | "service_delete_provider"
        );
        if deleting
            && self
                .relay
                .prepare_provider_release(&app.file, &before, &doc)?
                .is_some()
        {
            return Err((
                "invalid_request",
                "This provider deletion also changes relay accounts; use the provider deletion workflow",
            ));
        }
        let required = required_immediate_relay_bindings(&before, &doc);
        if !required.is_empty() {
            if self.relay.dirty() {
                return Err((
                    "unapplied_changes",
                    "Apply or discard relay changes before using a linked key",
                ));
            }
            let credentials = self.relay.materialization_credentials(&app.file)?;
            materialize_immediate_relay_bindings(&mut doc, &required, &credentials)?;
        }
        providers::rebuild_route_keys(&mut doc);
        self.save_provider_files(app, doc, relay_edit)?;
        if let Some(token) = pending_token {
            self.consume_pending_provider_key(session, &token);
        }
        if deleting {
            let kind = summary["auth_kind"].as_str().unwrap_or("api_key");
            let references = summary["provider_id"]
                .as_str()
                .map(|provider_id| providers::provider_account_refs(&before, provider_id))
                .unwrap_or_default();
            app.provider_auth
                .cleanup_deleted_provider(kind, &references);
        }
        if !summary.is_object() {
            summary = json!({"operation": operation});
        }
        summary["applied"] = true.into();
        self.record_action_summary("providers_models", summary.clone());
        app.activity.publish(self.rev, "dispatch");
        Ok(json!({"revision":self.rev,"action_summary":summary}))
    }

    fn provider_create_key(
        &self,
        session: &str,
        operation: &str,
        action: &Value,
    ) -> Result<(Option<String>, Option<String>), Failure> {
        let pending_add = matches!(operation, "provider_add" | "add_provider");
        let pending_token = if pending_add {
            pending_provider_token(action)?
        } else {
            None
        };
        let pending_credential = pending_token
            .as_deref()
            .map(|token| {
                self.pending_provider_create_value(session, token)?
                    .ok_or(("domain_error", "The staged API key is unavailable"))
            })
            .transpose()?;
        Ok((pending_token, pending_credential))
    }

    fn resolve_relay_selection(
        &self,
        app: &App,
        operation: &str,
        action: &mut Value,
    ) -> Result<(), Failure> {
        if operation == "provider_select_relay_station" {
            let provider_id = action["payload"]["provider_id"]
                .as_str()
                .ok_or(BAD)?
                .to_owned();
            let station_id = action["payload"]
                .get("station_id")
                .or_else(|| action["payload"].get("id"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or(BAD)?
                .to_owned();
            let source = self.relay.station_source(&app.file, &station_id)?;
            action["payload"] = json!({
                "provider_id": provider_id,
                "source": source,
            });
        }
        if matches!(
            operation,
            "provider_import_relay_key" | "model_select_relay_resource"
        ) {
            let data = &action["payload"];
            let source = self.relay.binding_source(&app.file, data)?;
            let mut payload = json!({
                "provider_id": data["provider_id"],
                "source": source,
                "api_key_name": source["api_key_name"],
            });
            if operation == "model_select_relay_resource" {
                payload["model_id"] = data["model_id"].clone();
            }
            action["payload"] = payload;
        }
        Ok(())
    }

    pub(crate) fn save_providers(&mut self, app: &App, doc: Value) -> Result<(), Failure> {
        self.save_provider_files(app, doc, None)
    }

    fn save_provider_files(
        &mut self,
        app: &App,
        doc: Value,
        relay_edit: Option<crate::relay::StationRelease>,
    ) -> Result<(), Failure> {
        let (raw, disabled) = Self::render_providers(doc, &self.disabled)?;
        let (draft, staged_disabled) = self.rebase_provider_draft(&raw, &disabled)?;
        app.ensure_managed_workers_for_text(&raw);
        let prepared = (|| {
            let cfg = Config::parse(&raw).map_err(|_| INVALID)?;
            self.validate_provider_commit(app)?;
            let revision = self.rev.checked_add(1).ok_or(BAD)?;
            let side = app.file.with_extension("disabled-models.yaml");
            let mut files = vec![ProviderEditFile::prepare(
                side,
                self.disabled.as_deref().map(str::as_bytes),
                disabled.as_deref().map(str::as_bytes),
            )?];
            if let Some(edit) = &relay_edit {
                let bytes =
                    serde_json::to_vec_pretty(&crate::relay::durable_document(&edit.document))
                        .map_err(|_| IO)?;
                files.push(ProviderEditFile::prepare(
                    crate::relay::data_path(&app.file, "relay-accounts.json"),
                    edit.baseline.as_deref().map(str::as_bytes),
                    Some(&bytes),
                )?);
            }
            if self.metadata_loaded {
                let path = app.admin.core_state_path();
                let baseline = regular_file_bytes(path).map_err(|_| IO)?;
                let mut metadata = self.metadata_document(app, None);
                metadata["revision"] = revision.into();
                files.push(ProviderEditFile::prepare(
                    path.to_path_buf(),
                    baseline.as_deref(),
                    Some(metadata.to_string().as_bytes()),
                )?);
            }
            // Check the whole baseline again after preparing every destination.
            // In particular, an unavailable metadata target must not commit the
            // provider document and then make run() report a failed operation.
            // The main document is the commit point. Recovery never rewrites
            // it, so startup's already-parsed configuration stays authoritative.
            files.push(ProviderEditFile::prepare(
                app.file.clone(),
                Some(self.original.as_bytes()),
                Some(raw.as_bytes()),
            )?);
            ProviderEditFile::commit_all(&app.file, &mut files)?;
            Ok(cfg)
        })();
        let cfg = match prepared {
            Ok(cfg) => cfg,
            Err(error) => {
                self.restore_committed_workers(app);
                return Err(error);
            }
        };
        self.invalidate_probes(&cfg);
        self.original = raw;
        self.disabled = disabled;
        self.draft = draft;
        self.staged_disabled = staged_disabled;
        if let Some(edit) = relay_edit {
            self.relay.accept_provider_edit(edit);
            self.reset_disk_baseline(app, "relay_accounts");
        }
        self.publish_config(app, cfg);
        Ok(())
    }

    fn rebase_provider_draft(
        &self,
        committed: &str,
        committed_disabled: &Option<String>,
    ) -> Result<(Option<String>, Option<Option<String>>), Failure> {
        if self.draft.is_none() && self.staged_disabled.is_none() {
            return Ok((None, None));
        }
        let base: Value = serde_yaml::from_str(&self.original).map_err(|_| INVALID)?;
        let local: Value = serde_yaml::from_str(&self.source()).map_err(|_| INVALID)?;
        let remote: Value = serde_yaml::from_str(committed).map_err(|_| INVALID)?;
        let merged = crate::webdav::merge::merge_value(Some(&base), Some(&local), Some(&remote))
            .map_err(|_| CONFLICT)?
            .ok_or(INVALID)?;
        let merged = serde_yaml::to_string(&merged).map_err(|_| INVALID)?;
        let draft = (merged != committed).then_some(merged);

        let disabled_value = |raw: Option<&String>| -> Result<Option<Value>, Failure> {
            raw.map(|raw| serde_yaml::from_str(raw).map_err(|_| INVALID))
                .transpose()
        };
        let base_disabled = disabled_value(self.disabled.as_ref())?;
        let local_disabled = disabled_value(
            self.staged_disabled
                .as_ref()
                .unwrap_or(&self.disabled)
                .as_ref(),
        )?;
        let remote_disabled = disabled_value(committed_disabled.as_ref())?;
        let merged_disabled = crate::webdav::merge::merge_value(
            base_disabled.as_ref(),
            local_disabled.as_ref(),
            remote_disabled.as_ref(),
        )
        .map_err(|_| CONFLICT)?;
        let merged_disabled = merged_disabled
            .map(|value| serde_yaml::to_string(&value).map_err(|_| INVALID))
            .transpose()?;
        validate_disabled(merged_disabled.as_deref())?;
        let staged_disabled = (merged_disabled != *committed_disabled).then_some(merged_disabled);
        Ok((draft, staged_disabled))
    }

    pub fn accept_sync(
        &mut self,
        app: &App,
        source: String,
        disabled: Option<String>,
        cfg: Config,
    ) {
        if self.original != source || self.disabled != disabled {
            self.disabled = disabled;
            self.original = source;
            self.invalidate_probes(&cfg);
            self.publish_keep_probes(app, cfg);
            app.activity.publish(self.rev, "webdav.sync");
        }
        self.reset_disk_baseline(app, "relay_accounts");
    }
    pub(crate) fn projected(&self) -> Result<Value, Failure> {
        Self::project_document(
            self.source(),
            self.staged_disabled
                .as_ref()
                .unwrap_or(&self.disabled)
                .as_deref(),
        )
    }
    fn project_document(source: &str, disabled: Option<&str>) -> Result<Value, Failure> {
        let mut doc = Config::parse_draft(source).map_err(|_| INVALID)?.doc;
        if let Some(raw) = disabled {
            let mut side: Value = serde_yaml::from_str(raw).map_err(|_| INVALID)?;
            for mut row in side["disabled_model_list"]
                .take()
                .as_array()
                .cloned()
                .ok_or(INVALID)?
            {
                if !row["model_info"].is_null() && !row["model_info"].is_object() {
                    return Err(INVALID);
                }
                row["model_info"]["x-young-router-model-enabled"] = false.into();
                doc["model_list"].as_array_mut().ok_or(INVALID)?.push(row);
            }
        }
        if let Some(rows) = doc["model_list"].as_array_mut() {
            crate::config::migrate_model_descriptions(rows);
        }
        providers::project_inline_providers(&mut doc);
        Ok(doc)
    }
    pub(crate) fn unmaterialized_relay_sources(
        &self,
        include_existing: bool,
    ) -> Result<Vec<Value>, Failure> {
        let projected = self.projected()?;
        let mut sources = providers::unmaterialized_relay_sources(&projected);
        if include_existing {
            return Ok(sources);
        }
        let baseline: Value = serde_yaml::from_str(&self.original).map_err(|_| INVALID)?;
        let existing = providers::unmaterialized_relay_sources(&baseline);
        sources.retain(|source| !existing.contains(source));
        Ok(sources)
    }
    pub(crate) fn stage_projected(&mut self, doc: Value) -> Result<(), Failure> {
        self.stage_projected_with_app(None, doc)
    }
    pub(crate) fn stage_projected_with_app(
        &mut self,
        app: Option<&App>,
        doc: Value,
    ) -> Result<(), Failure> {
        let (raw, disabled) = self.render_projected(doc)?;
        if let Some(app) = app {
            app.ensure_managed_workers_for_text(&raw);
        }
        let config = match Config::parse_draft(&raw) {
            Ok(config) => config,
            Err(_) => {
                if let Some(app) = app {
                    self.restore_committed_workers(app);
                }
                return Err(INVALID);
            }
        };
        self.invalidate_probes(&config);
        self.draft = (raw != self.original).then_some(raw);
        self.advance_settings_revision(1);
        self.staged_disabled = (disabled != self.disabled).then_some(disabled);
        Ok(())
    }
    fn render_projected(&self, doc: Value) -> Result<(String, Option<String>), Failure> {
        Self::render_providers(doc, self.staged_disabled.as_ref().unwrap_or(&self.disabled))
    }
    fn render_providers(
        mut doc: Value,
        previous: &Option<String>,
    ) -> Result<(String, Option<String>), Failure> {
        let mut inactive = vec![];
        let mut active = vec![];
        for mut row in doc["model_list"]
            .take()
            .as_array()
            .cloned()
            .ok_or(INVALID)?
        {
            let enabled = row["model_info"]["x-young-router-model-enabled"] != false
                && row["enabled"] != false;
            if let Some(info) = row["model_info"].as_object_mut() {
                info.remove("x-young-router-model-enabled");
            }
            if enabled {
                active.push(row)
            } else {
                inactive.push(row)
            }
        }
        doc["model_list"] = active.into();
        let mut side: Value = previous
            .as_deref()
            .map(serde_yaml::from_str)
            .transpose()
            .map_err(|_| INVALID)?
            .unwrap_or_else(|| json!({}));
        let disabled = if inactive.is_empty()
            && side
                .as_object()
                .is_some_and(|o| o.keys().all(|k| k == "disabled_model_list"))
        {
            None
        } else if side["disabled_model_list"].as_array() == Some(&inactive) {
            previous.clone()
        } else {
            side["disabled_model_list"] = inactive.into();
            Some(serde_yaml::to_string(&side).map_err(|_| INVALID)?)
        };
        validate_disabled(disabled.as_deref())?;
        let raw = serde_yaml::to_string(&doc).map_err(|_| INVALID)?;
        Ok((raw, disabled))
    }
    pub fn import_relay(
        &mut self,
        a: &Value,
        base: &str,
        inputs: &[(&Value, String)],
        independent: bool,
    ) -> Result<usize, Failure> {
        use crate::config::text;
        let mut doc = self.projected()?;
        let sid = text(&a["station_id"]);
        if sid.is_empty() {
            return Err(INVALID);
        }
        let provider = if independent {
            format!(
                "relay-{}",
                text(&a["id"]).chars().take(12).collect::<String>()
            )
        } else {
            doc["providers"]
                .as_object()
                .and_then(|p| {
                    p.iter()
                        .find(|(_, v)| v["x-young-router-provider-source"]["station_id"] == sid)
                })
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| format!("relay-{sid}"))
        };
        let mut p = doc["providers"][&provider].clone();
        if p.is_null() {
            p = json!({"api_base":base,"api_keys":[]});
            p["x-young-router-provider-source"] = if independent {
                json!({"kind":"custom"})
            } else {
                json!({"kind":"relay","station_id":sid})
            };
        }
        if p["api_base"] != base
            || if independent {
                p["x-young-router-provider-source"]["station_id"].is_string()
            } else {
                p["x-young-router-provider-source"]["station_id"] != sid
            }
        {
            return Err(INVALID);
        }
        if p["api_keys"].is_null() {
            p["api_keys"] = json!([])
        }
        if p["x-young-router-relay-keys"].is_null() {
            p["x-young-router-relay-keys"] = json!({"version":1,"slots":[]})
        }
        let mut count = 0;
        let mut names = std::collections::BTreeSet::new();
        let models = doc["model_list"].as_array_mut().ok_or(INVALID)?;
        for (r, key) in inputs {
            let source = if independent {
                json!({"kind":"independent"})
            } else {
                json!({"kind":"relay","station_id":sid,"account_id":a["id"],"resource_id":r["id"]})
            };
            let mut independent_label = text(&r["name"]).to_owned();
            if independent
                && inputs
                    .iter()
                    .filter(|(other, _)| other["name"] == r["name"])
                    .count()
                    > 1
            {
                let suffix = text(&r["id"]).rsplit('-').next().ok_or(INVALID)?;
                independent_label = format!("{independent_label} ({suffix})");
            }
            let slot = p["x-young-router-relay-keys"]["slots"]
                .as_array()
                .ok_or(INVALID)?
                .iter()
                .find(|s| {
                    s["source"] == source
                        && (!independent || s["api_key_name"] == independent_label)
                })
                .cloned();
            let (kid, name) = if let Some(slot) = slot {
                (slot["id"].clone(), slot["api_key_name"].clone())
            } else {
                let label = if independent {
                    independent_label
                } else {
                    [text(&a["label"]), text(&r["group_name"]), text(&r["name"])]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" / ")
                };
                let mut n = label.clone();
                let mut i = 2;
                while p["api_keys"]
                    .as_array()
                    .ok_or(INVALID)?
                    .iter()
                    .any(|k| k["name"] == n)
                {
                    n = format!("{label} ({i})");
                    i += 1;
                }
                let id = uuid::Uuid::new_v4().simple().to_string();
                p["x-young-router-relay-keys"]["slots"]
                    .as_array_mut()
                    .ok_or(INVALID)?
                    .push(json!({"id":id,"api_key_name":n,"source":source}));
                (id.into(), n.into())
            };
            let keys = p["api_keys"].as_array_mut().ok_or(INVALID)?;
            if let Some(entry) = keys.iter_mut().find(|k| k["name"] == name) {
                entry["value"] = key.clone().into()
            } else {
                keys.push(json!({"name":name,"value":key}))
            }
            if independent {
                models.retain(|m| {
                    m["model_info"]["provider"] != provider
                        || m["model_info"]["api_key_name"] != name
                });
            }
            for m in r["models"].as_array().ok_or(INVALID)? {
                let raw = text(m);
                if raw.is_empty() || raw.contains(char::is_control) {
                    return Err(INVALID);
                }
                let upstream = format!("openai/{raw}");
                let public = raw.to_lowercase();
                count += 1;
                if models.iter().any(|v| {
                    v["model_info"]["provider"] == provider
                        && v["model_info"]["x-young-router-provider-key-id"] == kid
                        && v["litellm_params"]["model"] == upstream
                }) {
                    continue;
                }
                let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
                models.push(json!({"model_name":public,"litellm_params":{"model":upstream,"api_base":base,"api_key":key},"model_info":{"id":id,"provider":provider,"api_key_name":name,"x-young-router-provider-key-id":kid}}));
                if independent {
                    let m = models.last_mut().ok_or(INVALID)?;
                    m["model_info"]["upstream_url_surface"] = "openai/responses".into();
                    m["litellm_params"]["order"] = 0.into();
                }
                names.insert(public);
            }
            for model in models.iter_mut().filter(|v| {
                v["model_info"]["provider"] == provider
                    && v["model_info"]["x-young-router-provider-key-id"] == kid
            }) {
                model["litellm_params"]["api_key"] = key.clone().into();
            }
        }
        if let Some(groups) = doc
            .pointer_mut("/litellm_settings/public_model_groups")
            .and_then(Value::as_array_mut)
        {
            for name in names {
                if !groups.contains(&name.clone().into()) {
                    groups.push(name.into());
                }
            }
        }
        doc["providers"][&provider] = p;
        providers::rebuild_route_keys(&mut doc);
        self.stage_projected(doc)?;
        Ok(count)
    }
    fn source(&self) -> &str {
        self.draft.as_deref().unwrap_or(&self.original)
    }
    pub(crate) fn webdav_draft(&self) -> Option<crate::webdav::Draft> {
        self.dav.clone()
    }
    pub(crate) fn stage_direct_api_key(&mut self, client: &str, target: &str, value: &str) -> bool {
        self.clients.stage_direct_api_key(client, target, value)
    }
    pub(crate) fn direct_api_key_staged(&self, client: &str, target: &str) -> bool {
        self.clients.direct_api_key_staged(client, target)
    }
    pub(crate) fn direct_api_key_value(&self, app: &App, client: &str) -> Result<String, Failure> {
        self.clients.direct_api_key(app, client)
    }
    pub(crate) fn stage_webdav_password(&mut self, app: &App, value: &str) -> Result<(), Failure> {
        let mut draft = match &self.dav {
            Some(draft) => draft.clone(),
            None => crate::webdav::Draft::load(&app.runtime, self.rev).map_err(|_| IO)?,
        };
        draft.set_password(value);
        self.dav = Some(draft);
        self.advance_settings_revision(1);
        app.activity.publish(self.rev, "webdav.secret");
        Ok(())
    }
    fn runtime_draft(&self, app: &App) -> Result<crate::runtime::Draft, Failure> {
        match &self.runtime_draft {
            Some(draft) => Ok(draft.clone()),
            None => app.settings.draft(),
        }
    }
    fn master_key(&self) -> Result<String, Failure> {
        if let Some(value) = &self.master_key_draft {
            return Ok(value.clone());
        }
        if let Some(value) = &self.master_key_base {
            return Ok(value.clone());
        }
        if let Some(value) = crate::config::host_key().map_err(|_| IO)? {
            return Ok(value);
        }
        crate::config::document_master_key(&self.projected()?).map_err(|_| INVALID)
    }
    fn master_key_from_text(raw: &str) -> String {
        let doc = serde_yaml::from_str::<Value>(raw)
            .ok()
            .unwrap_or(Value::Null);
        crate::config::document_master_key(&doc).unwrap_or_else(|_| DEFAULT_MASTER_KEY.to_owned())
    }
    pub(crate) fn runtime_secret_present(&self, app: &App, target: &str) -> Result<bool, Failure> {
        match target {
            crate::runtime::MASTER_KEY => Ok(!self.master_key()?.is_empty()),
            crate::runtime::WEB_PASSWORD | crate::runtime::VISION_CONFIG => self
                .runtime_draft(app)?
                .secret_present(target)
                .map_err(|_| SECRET_INVALID),
            _ => Err(SECRET_INVALID),
        }
    }
    pub(crate) fn runtime_secret_value(&self, app: &App, target: &str) -> Result<String, Failure> {
        match target {
            crate::runtime::MASTER_KEY => self.master_key(),
            crate::runtime::WEB_PASSWORD | crate::runtime::VISION_CONFIG => self
                .runtime_draft(app)?
                .secret_value(target)
                .map_err(|_| SECRET_INVALID),
            _ => Err(SECRET_INVALID),
        }
    }
    pub(crate) fn stage_runtime_secret(
        &mut self,
        app: &App,
        target: &str,
        value: &str,
    ) -> Result<bool, Failure> {
        match target {
            crate::runtime::MASTER_KEY => {
                let key = value.trim();
                if key.is_empty() {
                    return Err(("invalid_secret", "The API key cannot be empty"));
                }
                if !master_key_is_valid(key) {
                    return Err((
                        "invalid_secret",
                        "The API key contains unsupported characters",
                    ));
                }
                if crate::config::gateway_profile() && !crate::config::valid_gateway_key(key) {
                    return Err((
                        "invalid_secret",
                        "Use a non-default gateway key with at least 12 characters",
                    ));
                }
                if self.master_key_draft.is_none() {
                    self.master_key_base = Some(self.master_key()?);
                }
                self.master_key_draft = Some(key.to_owned());
                self.advance_settings_revision(1);
                app.activity.publish(self.rev, "runtime.secret");
                Ok(true)
            }
            crate::runtime::WEB_PASSWORD | crate::runtime::VISION_CONFIG => {
                let mut draft = self.runtime_draft(app)?;
                draft
                    .stage_secret(target, value)
                    .map_err(|_| SECRET_VALUE_INVALID)?;
                let present = draft.secret_present(target).map_err(|_| SECRET_INVALID)?;
                self.runtime_draft = Some(draft);
                self.advance_settings_revision(1);
                app.activity.publish(self.rev, "runtime.secret");
                Ok(present)
            }
            _ => Err(SECRET_INVALID),
        }
    }
    fn master_key_dirty(&self) -> bool {
        self.master_key_draft.is_some() && self.master_key_draft != self.master_key_base
    }
    pub fn probe_config(&self) -> Result<Config, Failure> {
        Config::parse(self.source()).map_err(|_| INVALID)
    }
    pub fn begin_probe(&mut self, id: &str) -> u64 {
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.pending_probes.insert(id.to_owned(), self.probe_seq);
        self.probe_seq
    }
    pub(crate) fn probe_current(&self, id: &str, sequence: u64) -> bool {
        self.pending_probes.get(id) == Some(&sequence)
    }
    pub fn finish_probe(
        &mut self,
        app: &App,
        id: &str,
        sequence: u64,
        result: &Value,
    ) -> Result<bool, Failure> {
        if !self.probe_current(id, sequence) {
            return Ok(false);
        }
        self.pending_probes.remove(id);
        let capture = &result["degradation"]["precision_capture"];
        if capture["status"] == "captured" {
            let mut doc = self.committed_providers()?;
            let (_, row) = doc["model_list"]
                .as_array_mut()
                .ok_or(INVALID)?
                .iter_mut()
                .enumerate()
                .find(|(index, row)| {
                    row["model_info"]["id"]
                        .as_str()
                        .map_or_else(|| id == format!("route-{index}"), |key| key == id)
                })
                .ok_or(INVALID)?;
            row["model_info"]["precision_reference"] = json!({
                "fingerprint": capture["fingerprint"],
                "model": capture["model"],
                "captured_at": capture["captured_at"],
            });
            self.save_providers(app, doc)?;
        }
        self.probe_overlay.insert(id.to_owned(), result.clone());
        Ok(true)
    }
    fn invalidate_probes(&mut self, next: &Config) {
        if self.pending_probes.is_empty() && self.probe_overlay.is_empty() {
            return;
        }
        let old = self.probe_config().ok();
        self.pending_probes
            .retain(|id, _| Self::probe_ids_unchanged(old.as_ref(), next, id));
        self.probe_overlay
            .retain(|id, _| Self::probe_ids_unchanged(old.as_ref(), next, id));
    }
    fn probe_ids_unchanged(old: Option<&Config>, next: &Config, id: &str) -> bool {
            let Some(before) = old
                .and_then(|c| c.routes.iter().find(|r| r.id == id))
            else {
                return false;
            };
            next.routes.iter().find(|r| r.id == id).is_some_and(|r| {
                // A probe describes the endpoint and model it measured. Order,
                // multiplier mode and presentation metadata are routing choices
                // and do not change any request or reading produced by a probe.
                // Compare the inputs explicitly so an unrelated edit cannot
                // cancel a running check or discard its result. `route_key` is
                // a derived display label rebuilt for untouched routes too.
                let same_probe_inputs = ["provider", "extra_headers", "headers"]
                    .into_iter()
                    .all(|key| r.info.get(key) == before.info.get(key));
                let same_references = ["reference_fingerprint", "precision_reference"]
                    .into_iter()
                    .all(|key| r.info.get(key) == before.info.get(key));
                let same_declared_window = r.context == before.context
                    && (!next
                        .routes
                        .iter()
                        .any(|candidate| candidate.name == r.name && candidate.id != id)
                        || old.and_then(|config| {
                            config
                                .routes
                                .iter()
                                .filter(|route| route.name == before.name)
                                .filter_map(|route| route.context)
                                .min()
                        }) == next
                            .routes
                            .iter()
                            .filter(|route| route.name == r.name)
                            .filter_map(|route| route.context)
                            .min());
                r.key == before.key
                    && r.base == before.base
                    && r.stored_model == before.stored_model
                    && r.upstream == before.upstream
                    && r.managed_provider == before.managed_provider
                    && r.native_gemini == before.native_gemini
                    && r.wire == before.wire
                    && r.fixed == before.fixed
                    && r.model_mode == before.model_mode
                    && r.image() == before.image()
                    && r.video() == before.video()
                    && r.audio == before.audio
                    && same_probe_inputs
                    && same_references
                    && r.name == before.name
                    && same_declared_window
            })
    }
    fn provider_validation(source: &str) -> Value {
        if Config::parse(source).is_ok() {
            json!({"valid":true,"issues":[]})
        } else {
            json!({"valid":false,"issues":[{"path":"config","code":"invalid_config","message":"Configuration validation failed","severity":"error"}]})
        }
    }

    pub(crate) fn chat_routes(app: &crate::Shared) -> Option<CachedSnapshot> {
        let core = app.core.try_lock().ok()?;
        let revision = core.rev;
        let source = core.source().to_owned();
        let disabled = core
            .staged_disabled
            .as_ref()
            .unwrap_or(&core.disabled)
            .clone();
        let probes = core.probe_overlay.clone();
        let windows = core.listing_windows.clone();
        let lanes = core.listing_lanes.clone();
        drop(core);
        let projected = Self::project_document(&source, disabled.as_deref()).ok()?;
        let providers = providers::summary(
            &projected,
            revision,
            Some(&probes),
            &app.file,
            &app.settings,
            &app.provider_auth,
            &windows,
            &lanes,
        );
        (revision == app.core_head.load(std::sync::atomic::Ordering::Acquire)).then(|| {
            CachedSnapshot {
                projected_revision: revision,
                result: serde_json::json!({"snapshot":{"domains":{"providers_models":providers}}}),
            }
        })
    }

    // Capture a single revision, then build the expensive provider projection
    // and relay bindings without serializing other requests behind this read.
    pub(crate) fn snapshot(
        app: &crate::Shared,
        session: &str,
        params: &Value,
    ) -> Result<Value, Failure> {
        let mut core = match app.core.try_lock() {
            Ok(core) => core,
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Some(current) = app.cached_snapshot() {
                    return Ok(current);
                }
                app.core.lock().map_err(|_| IO)?
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(IO),
        };
        let mut result = core.run(app, session, "snapshot", params)?;
        let revision = core.rev;
        let source = core.source().to_owned();
        let disabled = core
            .staged_disabled
            .as_ref()
            .unwrap_or(&core.disabled)
            .clone();
        let probes = core.probe_overlay.clone();
        let windows = core.listing_windows.clone();
        let lanes = core.listing_lanes.clone();
        let relay = core.relay.clone();
        drop(core);

        let projected = Self::project_document(&source, disabled.as_deref())?;
        let providers = providers::summary(
            &projected,
            revision,
            Some(&probes),
            &app.file,
            &app.settings,
            &app.provider_auth,
            &windows,
            &lanes,
        );
        result["snapshot"]["domains"]["providers_models"] = providers;
        result["snapshot"]["drafts"]["providers_models"]["validation"] =
            Self::provider_validation(&source);
        let disk = result["snapshot"]["disk"].take();
        relay.project(
            &app.file,
            "snapshot",
            &mut result,
            revision,
            Some(&projected),
            Some(&app.relay_http),
            &app.settings,
        )?;
        result["snapshot"]["disk"] = disk;
        result["snapshot"] = snapshot_contract(result["snapshot"].take());
        app.remember_snapshot(&result);
        Ok(result)
    }

    pub fn run(
        &mut self,
        app: &crate::Shared,
        session: &str,
        method: &str,
        p: &Value,
    ) -> Result<Value, Failure> {
        self.expire_pending_provider_keys();
        if method == "dispatch" && !immediate_runtime_dispatch(p) && immediate_provider_dispatch(p)?
        {
            reject_plaintext_secret_dispatch(&p["action"])?;
            if !self.revision_is_current(&p["revision"]) {
                return Err(CONFLICT);
            }
            // This path persists metadata together with the provider files and
            // must not run the fallible post-publication metadata write below.
            return self.dispatch_provider_immediately(app, session, &p["action"]);
        }
        let before_revision = self.rev;
        let before_intent = self.service_intent.clone();
        let mut result = self.run_inner(app, session, method, p);
        if self.rev != before_revision || self.service_intent != before_intent {
            let persisted = self.persist_metadata(app);
            let mutates = matches!(
                method,
                "dispatch" | "apply" | "reload" | "editor" | "import"
            );
            if let Err(error) = persisted {
                if result.is_ok() && mutates {
                    result = Err(error);
                }
            }
        }
        result
    }

    fn run_inner(
        &mut self,
        app: &crate::Shared,
        session: &str,
        method: &str,
        p: &Value,
    ) -> Result<Value, Failure> {
        let mut owned = p.clone();
        let p = &mut owned;
        let disk = || fs::read_to_string(&app.file).map_err(|_| IO);
        if method == "dispatch" {
            reject_plaintext_secret_dispatch(&p["action"])?;
            if let Some(action_type) = p["action"]["type"].as_str() {
                if !p["action"]["domain"].is_null() || !action_type.starts_with("service.") {
                    p["action"]["type"] = Value::String(normalize_action_name(action_type));
                }
            }
        }
        let apply_domains = (method == "apply")
            .then(|| Self::apply_domains(p))
            .transpose()?;
        let revision_before_refresh = self.rev;
        let settings_revision_before_refresh = self.settings_revision;
        if let Some(revision) = p.get("revision")
            && !matches!(method, "logs" | "import" | "import_preview")
        {
            let valid = if method == "apply" {
                revision_covers(
                    revision.as_u64(),
                    revision_before_refresh,
                    settings_revision_before_refresh,
                )
            } else {
                self.revision_is_current(revision)
            };
            if !valid {
                return Err(CONFLICT);
            }
        }
        if method == "dispatch" && p["action"]["domain"] == "logs" {
            return app
                .activity
                .dispatch(&app.admin.log_session(session), &p["action"]);
        }
        let requested_disk_domains = if matches!(method, "disk_state" | "staged") {
            Some(Self::requested_domains(p)?)
        } else {
            None
        };
        let disk_reloaded = match method {
            "snapshot" => self.refresh_external_disk_state(app, None),
            "disk_state" | "staged" => {
                let names: Vec<&str> = requested_disk_domains
                    .as_ref()
                    .expect("requested domains")
                    .iter()
                    .map(String::as_str)
                    .collect();
                self.refresh_external_disk_state(app, Some(&names))
            }
            "apply" => {
                let names: Vec<&str> = apply_domains
                    .as_ref()
                    .expect("apply domains")
                    .iter()
                    .map(String::as_str)
                    .collect();
                self.refresh_external_disk_state(app, Some(&names))
            }
            _ => false,
        };
        if disk_reloaded {
            app.activity.publish(self.rev, "disk.reload");
        }
        if method == "apply" {
            if p.get("revision").is_some() {
                p["revision"] = self.rev.into();
            }
            self.confirm_external_overwrites(
                app,
                p,
                apply_domains.as_ref().expect("apply domains"),
            )?;
        }
        if method == "dispatch"
            && p["action"]["type"]
                .as_str()
                .is_some_and(|action| action.starts_with("service."))
        {
            let _service_transition = app.service.transition_guard();
            let action = p["action"]["type"].as_str().ok_or(BAD)?;
            let operation = action.trim_start_matches("service.").replace('-', "_");
            let service_port = app.service.port();
            let autostart = app.runtime.join("autostart.enabled");
            let background = launch_background_state_path(&app.runtime);
            let auto_update_disabled = app.runtime.join("auto-update.disabled");
            #[allow(unused_mut)]
            let mut changed_state = false;
            let mut reset_transient_routing = false;
            let gateway_running = app
                .gateway_running
                .load(std::sync::atomic::Ordering::Acquire);
            let service_state = app.service.state(app);
            let mut service = json!({
                "running": service_state == "running",
                "state": service_state,
                "status": service_state,
                "port": service_port,
                "route_count": app.current().routes.len(),
                "auto_start_state": if autostart.is_file() { "enabled" } else { "disabled" },
                "launch_background_state": if background.is_file() { "enabled" } else { "disabled" },
                "auto_update_enabled": !auto_update_disabled.is_file(),
                "port_conflict": app.service.port_conflict_json()
            });
            if service_state != "running"
                && let Some(detail) = app.start_failure.lock().ok().and_then(|slot| slot.clone())
            {
                service["detail"] = detail.into();
            }
            if service_state == "running" {
                service["pid"] = std::process::id().into();
            }
            match operation.as_str() {
                "status" | "health" | "running" => {}
                "start" | "start_async" => {
                    self.service_intent = "running".into();
                    if service_state != "running" {
                        match fs::remove_file(app.runtime.join("service-stopped")) {
                            Ok(()) => {}
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => return Err(IO),
                        }
                        if self.draft.is_none() {
                            let reloaded = self.reload_service_config(app);
                            if let Err(error) = &reloaded
                                && let Ok(mut slot) = app.start_failure.lock()
                            {
                                *slot = Some(error.1.to_owned());
                            }
                            reloaded?;
                            service["revision"] = self.rev.into();
                            service["route_count"] = app.current().routes.len().into();
                        }
                        changed_state = true;
                    }
                    let started = app.service.start(app);
                    service["port"] = app.service.port().into();
                    service["port_conflict"] = app.service.port_conflict_json();
                    if let Err(error) = started {
                        service["running"] = false.into();
                        service["state"] = "stopped".into();
                        service["status"] = "stopped".into();
                        if (changed_state || error.0 == "port_occupied")
                            && service["revision"].is_null()
                        {
                            self.advance_projection_revision();
                        }
                        app.activity.publish(self.rev, "service");
                        return Err(error);
                    }
                    service["running"] = true.into();
                    service["state"] = "running".into();
                    service["status"] = "running".into();
                    reset_transient_routing |= changed_state;
                }
                // The Rust gateway serves directly from the current Config in
                // this process, so re-reading the saved document is the reload
                // operation. Applying a draft already publishes its parsed
                // Config and does not need a second process restart.
                "reload" => {
                    self.reload_service_config(app)?;
                    changed_state = true;
                    reset_transient_routing = true;
                    service["route_count"] = app.current().routes.len().into();
                    service["revision"] = self.rev.into();
                }
                "reclaim_port" => {
                    self.service_intent = "running".into();
                    if service_state != "running" {
                        match fs::remove_file(app.runtime.join("service-stopped")) {
                            Ok(()) => {}
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => return Err(IO),
                        }
                        if self.draft.is_none() {
                            let reloaded = self.reload_service_config(app);
                            if let Err(error) = &reloaded
                                && let Ok(mut slot) = app.start_failure.lock()
                            {
                                *slot = Some(error.1.to_owned());
                            }
                            reloaded?;
                            service["revision"] = self.rev.into();
                            service["route_count"] = app.current().routes.len().into();
                        }
                        changed_state = true;
                    }
                    let reclaimed = app.service.reclaim(app);
                    service["port"] = app.service.port().into();
                    service["port_conflict"] = app.service.port_conflict_json();
                    if let Err(error) = reclaimed {
                        service["running"] = false.into();
                        service["state"] = "stopped".into();
                        service["status"] = "stopped".into();
                        if changed_state && service["revision"].is_null() {
                            self.advance_projection_revision();
                        }
                        app.activity.publish(self.rev, "service");
                        return Err(error);
                    }
                    service["running"] = true.into();
                    service["state"] = "running".into();
                    service["status"] = "running".into();
                    reset_transient_routing |= changed_state;
                }
                "autostart_enable" | "autostart_disable" => {
                    if operation == "autostart_enable" {
                        if !autostart.is_file() {
                            save(&autostart, "1\n").map_err(|_| IO)?;
                            changed_state = true;
                        }
                        #[cfg(feature = "desktop")]
                        if app.desktop_control.is_some()
                            && crate::login_item::set_desktop(true).is_err()
                        {
                            let _ = fs::remove_file(&autostart);
                            return Err((
                                "autostart_unavailable",
                                "Launch at login could not be registered",
                            ));
                        }
                        service["auto_start_state"] = "enabled".into();
                    } else {
                        match fs::remove_file(&autostart) {
                            Ok(()) => changed_state = true,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => return Err(IO),
                        }
                        #[cfg(feature = "desktop")]
                        if app.desktop_control.is_some()
                            && crate::login_item::set_desktop(false).is_err()
                        {
                            return Err((
                                "autostart_unavailable",
                                "Launch at login could not be removed",
                            ));
                        }
                        service["auto_start_state"] = "disabled".into();
                    }
                }
                "autostart_status" => {}
                "launch_background_enable" | "launch_background_disable" => {
                    if operation == "launch_background_enable" {
                        if !background.is_file() {
                            save(&background, "1\n").map_err(|_| IO)?;
                            changed_state = true;
                        }
                        service["launch_background_state"] = "enabled".into();
                    } else {
                        match fs::remove_file(&background) {
                            Ok(()) => changed_state = true,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => return Err(IO),
                        }
                        service["launch_background_state"] = "disabled".into();
                    }
                }
                "launch_background_status" => {}
                "auto_update_enable" | "auto_update_disable" => {
                    if operation == "auto_update_enable" {
                        match fs::remove_file(&auto_update_disabled) {
                            Ok(()) => changed_state = true,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => return Err(IO),
                        }
                        service["auto_update_enabled"] = true.into();
                    } else {
                        if !auto_update_disabled.is_file() {
                            save(&auto_update_disabled, "1\n").map_err(|_| IO)?;
                            changed_state = true;
                        }
                        service["auto_update_enabled"] = false.into();
                    }
                }
                "stop" => {
                    self.service_intent = "stopped".into();
                    save(&app.runtime.join("service-stopped"), "1\n").map_err(|_| IO)?;
                    app.service.stop_internal(app)?;
                    changed_state = gateway_running;
                    service["running"] = false.into();
                    service["state"] = "stopped".into();
                    service["status"] = "stopped".into();
                    service["port_conflict"] = app.service.port_conflict_json();
                }
                "restart" => {
                    self.service_intent = "running".into();
                    match fs::remove_file(app.runtime.join("service-stopped")) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return Err(IO),
                    }
                    if self.draft.is_none() {
                        self.reload_service_config(app)?;
                        service["revision"] = self.rev.into();
                        service["route_count"] = app.current().routes.len().into();
                    }
                    changed_state = true;
                    if let Err(error) = app.service.restart(app) {
                        service["running"] = false.into();
                        service["state"] = "stopped".into();
                        service["status"] = "stopped".into();
                        service["port"] = app.service.port().into();
                        service["port_conflict"] = app.service.port_conflict_json();
                        if service["revision"].is_null() {
                            self.advance_projection_revision();
                        }
                        app.activity.publish(self.rev, "service");
                        return Err(error);
                    }
                    service["running"] = true.into();
                    service["state"] = "running".into();
                    service["status"] = "running".into();
                    service["port"] = app.service.port().into();
                    service["port_conflict"] = app.service.port_conflict_json();
                    reset_transient_routing = true;
                }
                _ => return Err(BAD),
            }
            if reset_transient_routing {
                app.activity.reset_transient_routing_state()?;
            }
            let reconciled = matches!(
                operation.as_str(),
                "start" | "start_async" | "reload" | "restart" | "reclaim_port"
            ) && {
                let before = self.disk_identity(app, "codex");
                let synced = self
                    .clients
                    .sync_codex_image_context_mcp(app, self.rev.saturating_add(1))
                    .unwrap_or(false);
                if synced && self.disk_identity(app, "codex") != before {
                    self.reset_disk_baseline(app, "codex");
                }
                synced
            };
            if (changed_state || reconciled) && service["revision"].is_null() {
                self.advance_projection_revision();
            }
            if service["running"] == true {
                service["pid"] = std::process::id().into();
            } else {
                service.as_object_mut().map(|object| object.remove("pid"));
            }
            app.activity.publish(self.rev, "service");
            return Ok(json!({"revision":self.rev}));
        }
        if method == "dispatch" && p["action"]["type"] == "model_list_plugin" {
            let (host, operation) = Self::model_list_plugin_target(&p["action"])?;
            let summary =
                crate::model_list_plugin::manage(&app.home, &host, &operation).map_err(|_| {
                    (
                        "plugin_operation_failed",
                        "Model-list-plugin operation failed",
                    )
                })?;
            return Ok(self.finish_model_list_plugin(app, &host, summary));
        }
        if method == "dispatch"
            && p["action"]["domain"] == "providers_models"
            && let Some(action_type) = p["action"]["type"].as_str()
            && matches!(
                action_type,
                "providers_import_codex_current"
                    | "provider_import_codex_current"
                    | "import_codex_current"
                    | "providers_import_claude_current"
                    | "provider_import_claude_current"
                    | "import_claude_current"
            )
        {
            let (client, home) = if action_type.ends_with("codex_current") {
                ("codex", current_client_home(app, "CODEX_HOME", ".codex"))
            } else {
                (
                    "claude",
                    current_client_home(app, "CLAUDE_CONFIG_DIR", ".claude"),
                )
            };
            let import_failure = (
                "domain_error",
                "Provider configuration could not be imported",
            );
            let imported =
                crate::import_current::import(client, &home).map_err(|_| import_failure)?;
            let mut doc = self.projected()?;
            crate::import_current::replace_config(&mut doc, &imported)
                .map_err(|_| import_failure)?;
            self.stage_projected_with_app(Some(app), doc)?;
            let summary = json!({
                "operation": "import",
                "summary": imported.get("summary").cloned().unwrap_or_else(|| json!({})),
            });
            self.record_action_summary("providers_models", summary.clone());
            return Ok(json!({"revision":self.rev,"action_summary":summary}));
        }
        if (method == "dispatch" && p["action"]["domain"] == "language")
            || (matches!(method, "apply" | "reload" | "validate")
                && (p["domain"] == "language" || p["domains"] == json!(["language"])))
        {
            let mut language = app.language.lock().unwrap();
            let mut draft = match &self.language_draft {
                Some(d) => d.clone(),
                None => language.draft()?,
            };
            match method {
                "dispatch" => {
                    draft.patch(&p["action"])?;
                    if normalize_action_name(p["action"]["type"].as_str().unwrap_or_default())
                        == "set_apply"
                    {
                        language.apply(&draft)?;
                        self.language_draft = None;
                        draft = language.draft()?;
                    } else {
                        self.language_draft = Some(draft.clone());
                    }
                }
                "validate" => {
                    return Ok(json!({"validate":{"valid":true,"issues":[],"revision":self.rev}}));
                }
                "reload" => {
                    language.reload()?;
                    self.language_draft = None;
                    draft = language.draft()?;
                }
                "apply" => {
                    if draft.dirty() {
                        language.apply(&draft)?;
                    }
                    self.language_draft = None;
                    draft = language.draft()?;
                }
                _ => unreachable!(),
            }
            drop(language);
            self.advance_settings_revision(1);
            app.activity.publish(self.rev, "language.settings");
            return Ok(
                json!({"revision":self.rev,"domain":"language","language":draft.snapshot(self.rev),"dirty":draft.dirty()}),
            );
        }
        if (method == "dispatch" && p["action"]["domain"] == "runtime")
            || (matches!(method, "apply" | "reload" | "validate")
                && (p["domain"] == "runtime" || p["domains"] == json!(["runtime"])))
        {
            let immediate = method == "dispatch" && immediate_runtime_dispatch(p);
            let mut draft = if immediate {
                if self.domain_dirty("runtime") {
                    return Err((
                        "unapplied_changes",
                        "Apply or discard the runtime draft before editing this setting",
                    ));
                }
                let mut draft = app.settings.draft()?;
                draft.patch(&p["action"])?;
                draft
            } else {
                self.runtime_draft(app)?
            };
            let mut master_key_changed = false;
            let mut committed = false;
            let mut codex_synced = false;
            match if immediate { "apply" } else { method } {
                "dispatch" => {
                    draft.patch(&p["action"])?;
                    self.runtime_draft = Some(draft.clone());
                }
                "validate" => {
                    return Ok(json!({"validate":{"valid":true,"issues":[],"revision":self.rev}}));
                }
                "reload" => {
                    self.reload_runtime_disk_state(app)?;
                    draft = app.settings.draft()?;
                    codex_synced = self
                        .clients
                        .sync_codex_image_context_mcp(app, self.rev.saturating_add(1))
                        .unwrap_or(false);
                    committed = true;
                }
                "apply" => {
                    let settings_changed = draft.dirty();
                    let key_changed = self.master_key_dirty();
                    let disk = || fs::read_to_string(&app.file).map_err(|_| IO);
                    let host_path = crate::config::host_key_path();
                    let mut previous_config = None;
                    let mut next_config = None;
                    if settings_changed {
                        draft.changed(&app.settings)?;
                    }
                    if key_changed {
                        let base = self.master_key_base.as_deref().ok_or(CONFLICT)?;
                        let wanted = self.master_key_draft.as_deref().ok_or(CONFLICT)?;
                        let current = if let Some(path) = &host_path {
                            fs::read_to_string(path).map_err(|_| IO)?
                        } else {
                            disk()?
                        };
                        let current_key = if host_path.is_some() {
                            current.trim().to_owned()
                        } else {
                            Self::master_key_from_text(&current)
                        };
                        if current_key != base {
                            return Err((
                                "revision_conflict",
                                "The provider configuration changed on disk; reload and try again",
                            ));
                        }
                        if let Some(path) = &host_path {
                            previous_config = Some(current);
                            crate::config::save(path, &format!("{wanted}\n")).map_err(|_| IO)?;
                        } else {
                            let updated = crate::master_key::rewrite_document(&current, wanted)
                                .map_err(|_| INVALID)?;
                            let parsed = Config::parse(&updated).map_err(|_| INVALID)?;
                            if parsed.key != wanted {
                                return Err((
                                    "persistence_error",
                                    "The API key could not be written",
                                ));
                            }
                            previous_config = Some(current);
                            next_config = Some(updated);
                            crate::config::save(&app.file, next_config.as_deref().unwrap())
                                .map_err(|_| IO)?;
                        }
                    }
                    if settings_changed && let Err(error) = app.settings.apply(&draft) {
                        if let Some(previous) = previous_config.as_deref() {
                            if let Some(path) = &host_path {
                                let _ = crate::config::save(path, previous);
                            } else {
                                let _ = crate::config::save(&app.file, previous);
                            }
                        }
                        return Err(error);
                    }
                    if settings_changed && let Some(runtime) = app.our_free_model.get() {
                        runtime.reload_settings();
                    }
                    if let Some(updated) = next_config.take() {
                        if let Some(staged) = &self.draft {
                            let mut value: Value =
                                serde_yaml::from_str(staged).map_err(|_| INVALID)?;
                            value["general_settings"]["master_key"] =
                                self.master_key_draft.clone().unwrap().into();
                            self.draft = Some(serde_yaml::to_string(&value).map_err(|_| INVALID)?);
                        }
                        self.original.clone_from(&updated);
                    }
                    if key_changed {
                        master_key_changed = true;
                        let fallback = if next_config.is_none() {
                            Some(disk()?)
                        } else {
                            None
                        };
                        let source = next_config
                            .as_deref()
                            .or(fallback.as_deref())
                            .ok_or(INVALID)?;
                        let cfg = Config::parse(source).map_err(|_| INVALID)?;
                        self.publish(app, cfg);
                    }
                    self.runtime_draft = None;
                    self.master_key_draft = None;
                    self.master_key_base = None;
                    draft = app.settings.draft()?;
                    codex_synced = self
                        .clients
                        .sync_codex_image_context_mcp(app, self.rev.saturating_add(1))
                        .unwrap_or(false);
                    committed = settings_changed || key_changed;
                }
                _ => unreachable!(),
            }
            self.advance_settings_revision(1);
            if committed {
                self.reset_disk_baseline(app, "runtime");
            }
            if codex_synced {
                self.reset_disk_baseline(app, "codex");
            }
            app.activity.publish(self.rev, "runtime.settings");
            if immediate {
                return Ok(json!({"revision":self.rev,"action_summary":{"applied":true}}));
            }
            return Ok(
                json!({"revision":self.rev,"domain":"runtime","runtime":draft.snapshot(self.rev),"dirty":draft.dirty() || self.master_key_dirty(),"master_key_changed":master_key_changed}),
            );
        }
        if (method == "dispatch" && p["action"]["domain"] == "webdav")
            || (matches!(method, "apply" | "reload" | "validate")
                && (p["domain"] == "webdav" || p["domains"] == json!(["webdav"])))
        {
            let dir = &app.runtime;
            let draft = match &self.dav {
                Some(v) => v.clone(),
                None => crate::webdav::Draft::load(dir, self.rev).map_err(|_| IO)?,
            };
            let mut committed = false;
            match method {
                "dispatch" => {
                    let mut next = draft;
                    next.patch(&p["action"]).map_err(|_| INVALID)?;
                    crate::webdav::snapshot(dir, &app.file, self.rev, Some(&next))
                        .map_err(|_| INVALID)?;
                    self.dav = next.dirty().then_some(next);
                }
                "validate" => {
                    return Ok(json!({"validate":{"valid":draft.valid(),"revision":self.rev}}));
                }
                "reload" => {
                    self.dav = None;
                    committed = true;
                }
                "apply" => {
                    if !draft.valid() {
                        return Err(INVALID);
                    }
                    if draft.changed(dir).map_err(|_| IO)? {
                        return Err(CONFLICT);
                    }
                    if self.dav.is_some() {
                        draft.apply(dir).map_err(|_| IO)?;
                        self.dav = None;
                        committed = true;
                    }
                }
                _ => return Err(INVALID),
            }
            self.advance_settings_revision(1);
            if committed {
                self.reset_disk_baseline(app, "webdav");
            }
            app.activity.publish(self.rev, "webdav.settings");
            let view = crate::webdav::snapshot(dir, &app.file, self.rev, self.dav.as_ref())
                .map_err(|_| INVALID)?;
            return Ok(
                json!({"revision":self.rev,"domain":"webdav","webdav":view,"dirty":self.dav.is_some()}),
            );
        }
        if (method == "dispatch" && p["action"]["domain"] == "relay_accounts")
            || (matches!(method, "apply" | "reload")
                && (p["domain"] == "relay_accounts" || p["domains"] == json!(["relay_accounts"])))
        {
            let config = self.projected()?;
            let active = app.current();
            let relay_action = crate::relay::normalize_action(&p["action"]["type"]);
            if method == "dispatch"
                && matches!(
                    relay_action.as_str(),
                    "prune_orphans" | "prune_orphan_stations"
                )
            {
                let removed = self.relay.prune_orphans(
                    &app.file,
                    &p["action"]["payload"],
                    &[&active.doc, &config],
                )?;
                if !removed.is_empty() {
                    self.advance_settings_revision(2);
                    self.reset_disk_baseline(app, "relay_accounts");
                    app.activity.publish(self.rev, "relay.prune_orphans");
                    self.record_action_entry(
                        "relay_accounts",
                        json!({"kind":"prune_orphans","removed":removed}),
                    );
                }
                return Ok(json!({"revision":self.rev,"removed":removed}));
            }
            let relay_before = self.relay.clone();
            let result = self.relay.run_at(
                &app.file,
                method,
                p,
                self.rev,
                self.settings_revision,
                &[&active.doc, &config],
            )?;
            let mut provider_dependency_summary = None;
            let mut provider_document_staged = false;
            if method == "dispatch" {
                let dependency_action = matches!(
                    relay_action.as_str(),
                    "station_remove"
                        | "relay_station_remove"
                        | "remove_station"
                        | "station_delete"
                        | "relay_station_delete"
                        | "account_delete"
                        | "relay_account_delete"
                        | "relay_delete"
                        | "account_remove"
                        | "relay_account_remove"
                        | "remove_account"
                        | "api_key_delete"
                        | "relay_api_key_delete"
                        | "account_api_key_delete"
                        | "api_key_detach"
                        | "relay_api_key_detach"
                        | "account_api_key_detach"
                        | "api_key_set_auto_grouping"
                        | "relay_api_key_set_auto_grouping"
                        | "account_api_key_set_auto_grouping"
                        | "account_set_auto_grouping"
                        | "relay_account_set_auto_grouping"
                        | "api_key_auto_group_align"
                        | "relay_api_key_auto_group_align"
                        | "account_auto_group_align"
                        | "relay_account_auto_group_align"
                );
                let details = result.get("details").cloned().unwrap_or_else(|| json!({}));
                if dependency_action && let Some(resources) = details.get("resources") {
                    let policy = match details["dependency_policy"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                    {
                        "delete_models" | "delete" => Some("delete"),
                        "detach" | "release" => Some("detach"),
                        "detach_disabled" => Some("detach_disabled"),
                        "rebind" => Some("rebind"),
                        _ => None,
                    }
                    .ok_or((
                        "domain_error",
                        "Linked model dependency handling is unavailable",
                    ))?;
                    let rebind = p["action"]["payload"].get("rebind");
                    let mut dependency_doc = config.clone();
                    let outcome = crate::providers::apply_relay_dependency_policy(
                        &mut dependency_doc,
                        resources,
                        policy,
                        rebind,
                    )
                    .map_err(|error| {
                        self.relay = relay_before.clone();
                        let _ = error;
                        (
                            "domain_error",
                            "Linked model dependency handling is unavailable",
                        )
                    })?;
                    if outcome["issues"]
                        .as_array()
                        .is_some_and(|issues| !issues.is_empty())
                    {
                        self.relay = relay_before.clone();
                        return Err((
                            "domain_error",
                            "Linked model dependency handling could not be completed",
                        ));
                    }
                    if let Err(error) = self.stage_projected_with_app(Some(app), dependency_doc) {
                        self.relay = relay_before;
                        return Err(error);
                    }
                    provider_document_staged = true;
                    provider_dependency_summary = Some(outcome);
                }
                if relay_action == "station_update" {
                    let requested_origin = p["action"]["payload"]
                        .get("origin")
                        .or_else(|| p["action"]["payload"].get("base_url"))
                        .filter(|value| !value.is_null())
                        .map(crate::relay::normalize_relay_origin);
                    let requested_origin = match requested_origin {
                        Some(Ok(origin)) => Some(origin),
                        Some(Err(_)) => {
                            self.relay = relay_before;
                            return Err(("domain_error", "Relay station is unavailable"));
                        }
                        None => None,
                    };
                    let station_id = p["action"]["payload"]
                        .get("id")
                        .or_else(|| p["action"]["payload"].get("station_id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    let mut projected = json!({"snapshot":{}});
                    if let Err(error) = self.relay.project(
                        &app.file,
                        "snapshot",
                        &mut projected,
                        self.rev,
                        Some(&config),
                        Some(&app.relay_http),
                        &app.settings,
                    ) {
                        self.relay = relay_before;
                        return Err(error);
                    }
                    let stations = projected["snapshot"]["relay_accounts"]["stations"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let station = stations
                        .iter()
                        .find(|station| {
                            !station_id.is_empty()
                                && station["id"].as_str() == Some(station_id.as_str())
                        })
                        .or_else(|| {
                            requested_origin.as_ref().and_then(|requested| {
                                stations.iter().find(|station| {
                                    station["origin"].as_str().is_some_and(|origin| {
                                        origin.trim_end_matches('/') == requested
                                    })
                                })
                            })
                        })
                        .cloned()
                        .ok_or(("domain_error", "Relay station is unavailable"));
                    let station = match station {
                        Ok(station) => station,
                        Err(error) => {
                            self.relay = relay_before;
                            return Err(error);
                        }
                    };
                    let mut provider_doc = config.clone();
                    if let Err(error) = crate::providers::sync_relay_station_origin(
                        &mut provider_doc,
                        &station_id,
                        station["id"].as_str().unwrap_or_default(),
                        station["origin"].as_str().unwrap_or_default(),
                        station["name"].as_str().unwrap_or_default(),
                    ) {
                        self.relay = relay_before;
                        return Err((
                            "domain_error",
                            if error.to_string().contains("already exists") {
                                "A provider with this name already exists"
                            } else {
                                "Relay station is unavailable"
                            },
                        ));
                    }
                    if let Err(error) = self.stage_projected_with_app(Some(app), provider_doc) {
                        self.relay = relay_before;
                        return Err(error);
                    }
                    provider_document_staged = true;
                }
            }
            if method == "reload" {
                app.relay_http.restore_from_journal(&app.file)?;
            }
            if !provider_document_staged {
                self.advance_settings_revision(1);
            }
            if matches!(method, "apply" | "reload") {
                self.reset_disk_baseline(app, "relay_accounts");
            }
            app.activity.publish(self.rev, method);
            if let Some(summary) = provider_dependency_summary {
                self.record_action_summary("providers_models", summary.clone());
                self.record_action_entry("providers_models", summary);
            }
            if method == "dispatch"
                && let Some(details) = result.get("details").and_then(Value::as_object)
            {
                let mut summary = serde_json::Map::new();
                for key in ["detected_type", "confidence", "resource_status"] {
                    if let Some(value) = details.get(key) {
                        summary.insert(key.into(), value.clone());
                    }
                }
                if !summary.is_empty() {
                    self.record_action_entry("relay_accounts", Value::Object(summary));
                }
            }
            return Ok(result);
        }
        if let Some(result) = self.clients.run(app, session, method, p, self.rev) {
            let (value, changed) = result?;
            if changed {
                self.advance_settings_revision(1);
                app.activity.publish(self.rev, method);
            }
            let requested: Vec<String> = p["domains"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|| {
                    p["domain"]
                        .as_str()
                        .map(|domain| vec![domain.to_owned()])
                        .unwrap_or_default()
                });
            if method == "reload" || (method == "apply" && changed) {
                for domain in &requested {
                    if matches!(
                        domain.as_str(),
                        "codex" | "claude" | "antigravity" | "clients"
                    ) {
                        self.reset_disk_baseline(app, domain);
                    }
                }
            } else if method == "dispatch" {
                let action = p["action"]["type"]
                    .as_str()
                    .unwrap_or_default()
                    .replace(['.', '-'], "_")
                    .to_ascii_lowercase();
                match action.as_str() {
                    "use_local_api" | "leave_local_api"
                        if p["action"]["domain"] == "claude" && value["applied"] == true =>
                    {
                        self.reset_disk_baseline(app, "claude");
                    }
                    "use_direct_api" => {
                        if let Some(domain) = p["action"]["domain"].as_str() {
                            self.reset_disk_baseline(app, domain);
                            if domain == "claude" {
                                self.reset_disk_baseline(app, "clients");
                            }
                        }
                    }
                    "codex_model_catalog_set" => self.reset_disk_baseline(app, "codex"),
                    "antigravity_api_set" => self.reset_disk_baseline(app, "antigravity"),
                    _ => {}
                }
            }
            return Ok(value);
        }
        if method == "disk_state" {
            let requested = requested_disk_domains
                .as_ref()
                .expect("disk_state requested domains");
            return Ok(json!({
                "revision": self.rev,
                "disk": self.disk_json(Some(requested)),
            }));
        }
        let dirty = self.draft.is_some() || self.staged_disabled.is_some();
        let revision = self.rev;
        let dav_dirty = self.dav.is_some();
        let dav_base = self.dav.as_ref().map_or(revision, |d| d.base_revision);
        let dav_valid = self.dav.as_ref().is_none_or(crate::webdav::Draft::valid);
        let dav_validation = if dav_valid {
            json!({"valid":true,"issues":[]})
        } else {
            json!({"valid":false,"issues":[{"path":"url","code":"invalid_config","message":"WebDAV URL is required before enabling sync","severity":"error"}]})
        };
        let validation = || {
            if method == "snapshot" {
                Value::Null
            } else {
                Self::provider_validation(self.source())
            }
        };
        let runtime_draft = match &self.runtime_draft {
            Some(d) => d.clone(),
            None => app.settings.draft()?,
        };
        let language_draft = match &self.language_draft {
            Some(d) => d.clone(),
            None => app.language.lock().unwrap().draft()?,
        };
        let runtime_dirty = runtime_draft.dirty() || self.master_key_dirty();
        let drafts = || json!({"webdav":{"base_revision":dav_base,"edited":dav_dirty,"dirty":dav_dirty,"validation":dav_validation},"providers_models":{"base_revision":self.base,"edited":dirty,"dirty":dirty,"validation":validation()},"runtime":{"base_revision":revision,"edited":runtime_dirty,"dirty":runtime_dirty,"validation":{"valid":true,"issues":[]}},"language":{"base_revision":revision,"edited":language_draft.dirty(),"dirty":language_draft.dirty(),"validation":{"valid":true,"issues":[]}},"logs":{"base_revision":revision,"edited":false,"dirty":false,"validation":{"valid":true,"issues":[]}}});
        let risks = if requested_disk_domains
            .as_ref()
            .is_some_and(|domains| domains.iter().any(|domain| domain == "claude"))
        {
            json!({"claude": self.clients.claude_risk_confirmations(app)})
        } else {
            json!({})
        };
        let service_port = app.service.port();
        let port_conflict = app.service.port_conflict_json();
        let service_dav = crate::webdav::service_summary(&app.runtime);
        let service_state = app.service.state(app);
        let service_running = service_state == "running";
        let mut service = json!({
            "running": service_running,
            "state": service_state,
            "status": service_state,
            "port": service_port,
            "route_count": app.current().routes.len(),
            "auto_start_state": if app.runtime.join("autostart.enabled").is_file() { "enabled" } else { "disabled" },
            "launch_background_state": if launch_background_state_path(&app.runtime).is_file() { "enabled" } else { "disabled" },
            "auto_update_enabled": !app.runtime.join("auto-update.disabled").is_file(),
            "port_conflict": port_conflict,
            "route_recovery": app.activity.recovery_summary(),
            "webdav": service_dav
        });
        if service_running {
            service["pid"] = std::process::id().into();
            if let Ok(mut slot) = app.start_failure.lock() {
                *slot = None;
            }
        } else if let Some(detail) = app.start_failure.lock().ok().and_then(|slot| slot.clone()) {
            service["detail"] = detail.into();
        }
        let result = match method {
            "snapshot" => {
                let antigravity = self.clients.antigravity_snapshot(app, revision);
                let webdav = crate::webdav::snapshot(
                    &app.runtime,
                    &app.file,
                    revision,
                    self.dav.as_ref(),
                )
                .unwrap_or_else(
                    |_| json!({"domain":"webdav","revision":revision,"error":"invalid_settings"}),
                );
                let runtime = runtime_draft.snapshot(revision);
                let language = language_draft.snapshot(revision);
                let logs = app
                    .activity
                    .domain_snapshot(&app.admin.log_session(session));
                json!({"snapshot":{
                    "revision":revision,"projected_revision":revision,"protocol_version":1,
                    "core_instance_id":self.instance,"service":service,"logs":logs["tabs"],
                    "action_summaries":self.action_summaries,
                    "domains":{"webdav":webdav,"runtime":runtime,"language":language,"logs":logs,"antigravity":antigravity},
                    "drafts":drafts()
                }})
            }
            "staged" => {
                json!({"revision":revision,"projected_revision":revision,"drafts":drafts(),"service":service,"risks":risks})
            }
            "validate" => json!({"validate":validation()}),
            "export" | "import_preview" | "import" => {
                let combined = p["sections"].as_array().is_some_and(|items| {
                    items.len() == 2
                        && items
                            .iter()
                            .all(|v| v == "runtime" || v == "providers_models")
                });
                let config = if combined {
                    &self.original
                } else {
                    self.draft.as_ref().unwrap_or(&self.original)
                };
                let disabled = if combined {
                    &self.disabled
                } else {
                    self.staged_disabled.as_ref().unwrap_or(&self.disabled)
                };
                let language = language_draft.snapshot(revision);
                let mut package_domains = serde_json::Map::new();
                if method == "export" {
                    for name in p["sections"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        let value = match name {
                            "relay_accounts" => Some(self.relay.package_export(&app.file)?),
                            "codex" | "claude" => Some(self.clients.package_export(app, name)?),
                            "webdav" => {
                                let draft = match &self.dav {
                                    Some(draft) => draft.clone(),
                                    None => crate::webdav::Draft::load(&app.runtime, revision)
                                        .map_err(|_| INVALID)?,
                                };
                                Some(draft.package_export())
                            }
                            _ => None,
                        };
                        if let Some(value) = value {
                            package_domains.insert(name.to_owned(), value);
                        }
                    }
                }
                let package_relay = &self.relay;
                let package_dav = self.dav.clone();
                let package_dirty = json!({
                    "providers_models": dirty,
                    "relay_accounts": self.relay.dirty(),
                    "codex": self.clients.dirty("codex"),
                    "claude": self.clients.dirty("claude"),
                    "webdav": self.dav.is_some(),
                })
                .as_object()
                .cloned()
                .unwrap_or_default();
                let relay_config = self.projected()?;
                let active = app.current();
                let validate_other = |domain: &str,
                                      payload: &Value,
                                      sections: &serde_json::Map<String, Value>|
                 -> Result<(), Failure> {
                    match domain {
                        "relay_accounts" => {
                            let imported_config = sections
                                .get("providers_models")
                                .and_then(|section| section.pointer("/document/config"))
                                .and_then(Value::as_str)
                                .map(|raw| Config::parse(raw).map(|config| config.doc))
                                .transpose()
                                .map_err(|_| {
                                    ("invalid_package", "Invalid configuration package")
                                })?;
                            let config = imported_config.as_ref().unwrap_or(&relay_config);
                            package_relay
                                .package_validate(&app.file, payload, &[&active.doc, config])
                                .map_err(|_| ("invalid_package", "Invalid configuration package"))
                        }
                        "codex" | "claude" => crate::clients::Documents::package_validate(
                            app, domain, payload, revision,
                        )
                        .map_err(|_| ("invalid_package", "Invalid configuration package")),
                        "webdav" => {
                            let mut draft = match &package_dav {
                                Some(draft) => draft.clone(),
                                None => crate::webdav::Draft::load(&app.runtime, revision)
                                    .map_err(|_| INVALID)?,
                            };
                            draft
                                .package_import(payload)
                                .map_err(|_| ("invalid_package", "Invalid configuration package"))
                        }
                        _ => Err(INVALID),
                    }
                };
                let mut active_settings_paths = vec![
                    app.file.with_extension("disabled-models.yaml"),
                    app.settings.path().to_path_buf(),
                ];
                active_settings_paths.push(app.file.clone());
                let (mut result, stage) = self.packages.execute(
                    method,
                    session,
                    p,
                    revision,
                    self.settings_revision,
                    config,
                    disabled.as_deref(),
                    language["choice"].as_str().unwrap(),
                    language_draft.dirty(),
                    &runtime_draft,
                    &app.settings,
                    &package_domains,
                    &package_dirty,
                    &active_settings_paths,
                    &validate_other,
                )?;
                if let Some(imported) = stage {
                    let relay_config = if let Some(pair) = &imported.providers {
                        Config::parse(&pair.config)
                            .map_err(|_| ("invalid_package", "Invalid configuration package"))?
                            .doc
                    } else {
                        self.projected()?
                    };
                    let active = app.current();
                    for (domain, payload) in &imported.other {
                        match domain.as_str() {
                            "relay_accounts" => self.relay.package_validate(
                                &app.file,
                                payload,
                                &[&active.doc, &relay_config],
                            )?,
                            "codex" | "claude" => crate::clients::Documents::package_validate(
                                app, domain, payload, self.rev,
                            )?,
                            "webdav" => {
                                let mut draft = match &self.dav {
                                    Some(draft) => draft.clone(),
                                    None => crate::webdav::Draft::load(&app.runtime, self.rev)
                                        .map_err(|_| INVALID)?,
                                };
                                draft.package_import(payload).map_err(|_| INVALID)?;
                            }
                            _ => return Err(INVALID),
                        }
                    }
                    let mut language = language_draft.clone();
                    if let Some(choice) = &imported.language {
                        language.patch(&json!({"type":"set","payload":{"language":choice}}))?;
                    }
                    if let Some(pair) = imported.providers {
                        self.stage(app, pair.config)?;
                        self.staged_disabled =
                            (pair.disabled != self.disabled).then_some(pair.disabled);
                    } else {
                        self.advance_settings_revision(1);
                    }
                    if imported.language.is_some() {
                        self.language_draft = Some(language);
                    }
                    if let Some(draft) = imported.runtime {
                        self.runtime_draft = Some(draft);
                    }
                    for (domain, payload) in imported.other {
                        match domain.as_str() {
                            "relay_accounts" => {
                                let config = self.projected()?;
                                let active = app.current();
                                self.relay.package_import(
                                    &app.file,
                                    &payload,
                                    self.rev,
                                    &[&active.doc, &config],
                                )?;
                            }
                            "codex" | "claude" => self
                                .clients
                                .package_import(app, &domain, &payload, self.rev)?,
                            "webdav" => {
                                let mut draft = match &self.dav {
                                    Some(draft) => draft.clone(),
                                    None => crate::webdav::Draft::load(&app.runtime, self.rev)
                                        .map_err(|_| INVALID)?,
                                };
                                draft.package_import(&payload).map_err(|_| INVALID)?;
                                self.dav = Some(draft);
                            }
                            _ => return Err(INVALID),
                        }
                        self.advance_settings_revision(1);
                    }
                    result["revision"] = self.rev.into();
                }
                result
            }
            "editor" => {
                if p.get("text").is_some() {
                    return Err(INVALID_EDITOR);
                }
                if p["domain"] != "webdav" {
                    return Err(INVALID_EDITOR);
                }
                let document = p["document"].as_str().ok_or(INVALID_EDITOR)?;
                let (text, baseline) =
                    crate::webdav::conflict_document(&app.file, &app.runtime, document)?;
                let editor_token = self.register_webdav_editor(session);
                json!({
                    "editor_token": editor_token,
                    "domain": "webdav",
                    "document": document,
                    "revision": self.rev,
                    "text": text,
                    "baseline": baseline,
                })
            }
            "dispatch" => {
                if !self.revision_is_current(&p["revision"])
                    || p["action"]["domain"] != "providers_models"
                {
                    return Err(BAD);
                }
                let operation =
                    normalize_action_name(p["action"]["type"].as_str().unwrap_or_default());
                let mut action = p["action"].clone();
                if matches!(
                    operation.as_str(),
                    "cancel" | "reset" | "reload" | "restore_defaults"
                ) {
                    self.clear_pending_provider_keys(session);
                    self.draft = None;
                    self.staged_disabled = None;
                    self.pending_probes.clear();
                    self.probe_overlay.clear();
                    app.reconcile_managed_workers_for_text(&self.original);
                    let cfg = match Config::parse(&self.source()) {
                        Ok(config) => config,
                        Err(_) => {
                            self.restore_committed_workers(app);
                            return Err(INVALID);
                        }
                    };
                    self.invalidate_probes(&cfg);
                    self.advance_settings_revision(1);
                    app.activity.publish(self.rev, method);
                    return Ok(json!({"revision":self.rev}));
                }
                if operation == "provider_discard_pending_key" {
                    let token = p["action"]["payload"]["pending_api_key"]
                        .as_str()
                        .unwrap_or_default()
                        .trim();
                    self.discard_pending_provider_key(session, token)?;
                    self.advance_settings_revision(1);
                    app.activity.publish(self.rev, method);
                    return Ok(json!({"revision":self.rev}));
                }
                let commits_provider = matches!(
                    operation.as_str(),
                    "provider_delete"
                        | "delete_provider"
                        | "service_provider_delete"
                        | "service_delete_provider"
                        | "provider_relay_key_delete"
                );
                if commits_provider {
                    self.require_clean_provider_edit()?;
                }
                let mut doc = self.projected()?;
                if operation == "provider_relay_key_delete" {
                    if disk()? != self.original || read_disabled(&app.file)? != self.disabled {
                        return Err(CONFLICT);
                    }
                    let provider_id = action["payload"]["provider_id"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .ok_or(BAD)?;
                    let source = action["payload"]["source"]
                        .as_object()
                        .map(|_| action["payload"]["source"].clone())
                        .ok_or(BAD)?;
                    let provider = doc["providers"]
                        .get(provider_id)
                        .filter(|value| value.is_object())
                        .ok_or(BAD)?;
                    let station_id = source["station_id"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .ok_or(BAD)?;
                    if provider["x-young-router-provider-source"]["station_id"] != station_id
                        && !provider["x-young-router-relay-keys"]["slots"]
                            .as_array()
                            .is_some_and(|slots| {
                                slots.iter().any(|slot| {
                                    slot["source"]["kind"] == "relay"
                                        && slot["source"]["station_id"] == station_id
                                        && slot["source"]["account_id"] == source["account_id"]
                                        && slot["source"]["resource_id"] == source["resource_id"]
                                })
                            })
                    {
                        return Err(BAD);
                    }
                    let affected =
                        providers::detach_relay_resource(&mut doc, &source).map_err(|_| INVALID)?;
                    let mut relay = self.relay.clone();
                    let staged = relay.run_at(
                        &app.file,
                        "dispatch",
                        &json!({
                            "revision": revision,
                            "action": {
                                "type": "api_key.delete",
                                "payload": {
                                    "account_id": source["account_id"],
                                    "resource_id": source["resource_id"],
                                    "dependency_policy": "detach_disabled"
                                }
                            }
                        }),
                        revision,
                        self.settings_revision,
                        &[&doc],
                    )?;
                    let (raw, disabled) = self.render_projected(doc)?;
                    let cfg = Config::parse(&raw).map_err(|_| INVALID)?;
                    let side = app.file.with_extension("disabled-models.yaml");
                    let changed = disabled != self.disabled;
                    if changed {
                        write_disabled(&side, disabled.as_deref())?;
                    }
                    if save(&app.file, &raw).is_err() {
                        if changed {
                            write_disabled(&side, self.disabled.as_deref())?;
                        }
                        return Err(IO);
                    }
                    self.original = raw;
                    self.disabled = disabled;
                    self.staged_disabled = None;
                    self.draft = None;
                    self.relay = relay;
                    self.invalidate_probes(&cfg);
                    self.publish(app, cfg);
                    let summary = json!({
                        "operation": "provider_relay_key_delete",
                        "provider_id": provider_id,
                        "station_id": station_id,
                        "account_id": source["account_id"],
                        "resource_id": source["resource_id"],
                        "detached_disabled_models": affected,
                        "relay_operation": staged["details"]
                    });
                    self.record_action_summary("providers_models", summary.clone());
                    self.record_action_entry("relay_accounts", summary.clone());
                    return Ok(json!({
                        "revision": self.rev,
                        "action_summary": summary,
                        "relay": staged
                    }));
                }
                let (pending_token, pending_credential) =
                    self.provider_create_key(session, &operation, &action)?;
                self.resolve_relay_selection(app, &operation, &mut action)?;
                let mut summary = if matches!(
                    operation.as_str(),
                    "providers_import_selected" | "provider_import_selected" | "import_selected"
                ) {
                    let payload = action["payload"].as_object().ok_or(BAD)?;
                    if let Some(token) = payload
                        .get("file_token")
                        .or_else(|| payload.get("fileToken"))
                        .filter(|token| !token.is_null())
                    {
                        let path = self.packages.import_path(session, token)?;
                        action["payload"] = json!({"path": path.to_string_lossy()});
                    }
                    let source = action["payload"]["path"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .ok_or(("domain_error", "Select a provider configuration file"))?;
                    let imported =
                        crate::import_external::import_explicit(std::path::Path::new(source))
                            .map_err(|(_, message)| ("domain_error", message))?;
                    let rows = imported["providers"].as_array().ok_or((
                        "domain_error",
                        "Provider configuration could not be imported",
                    ))?;
                    let pair = crate::package::Pair {
                        config: self.source().to_owned(),
                        disabled: match &self.staged_disabled {
                            Some(disabled) => disabled.clone(),
                            None => self.disabled.clone(),
                        },
                    };
                    let imported_pair =
                        crate::package::providers::import(pair, &Value::Array(rows.clone()))
                            .map_err(|_| {
                                (
                                    "domain_error",
                                    "Provider configuration could not be imported",
                                )
                            })?;
                    let mut imported_doc = Config::parse(&imported_pair.config)
                        .map_err(|_| INVALID)?
                        .doc;
                    if let Some(disabled) = imported_pair.disabled {
                        let mut side: Value =
                            serde_yaml::from_str(&disabled).map_err(|_| INVALID)?;
                        for mut row in side["disabled_model_list"]
                            .as_array_mut()
                            .ok_or(INVALID)?
                            .drain(..)
                        {
                            row["model_info"]["x-young-router-model-enabled"] = false.into();
                            imported_doc["model_list"]
                                .as_array_mut()
                                .ok_or(INVALID)?
                                .push(row);
                        }
                    }
                    doc = imported_doc;
                    json!({
                        "operation":"import",
                        "summary":imported.get("summary").cloned().unwrap_or_else(|| json!({})),
                    })
                } else {
                    let dispatched = if operation == "model_discard_added" {
                        providers::dispatch_with_baseline(
                            &mut doc,
                            &action,
                            pending_credential.as_deref(),
                            Some(&self.original),
                        )
                    } else {
                        providers::dispatch(&mut doc, &action, pending_credential.as_deref())
                    };
                    dispatched.map_err(|error| provider_action_failure(&error))?
                };
                if matches!(
                    operation.as_str(),
                    "provider_clear_key" | "clear_provider_key"
                ) {
                    let provider_id = action["payload"]["provider_id"]
                        .as_str()
                        .or_else(|| action["payload"]["provider"].as_str())
                        .unwrap_or_default();
                    let route_ids: std::collections::HashSet<String> = doc["model_list"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|row| row["model_info"]["provider"] == provider_id)
                        .map(|row| {
                            row["model_info"]["id"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned()
                        })
                        .filter(|id| !id.is_empty())
                        .collect();
                    self.pending_probes.retain(|id, _| !route_ids.contains(id));
                    self.probe_overlay.retain(|id, _| !route_ids.contains(id));
                }
                if matches!(operation.as_str(), "set_raw" | "setraw" | "set" | "replace") {
                    self.pending_probes.clear();
                    self.probe_overlay.clear();
                }
                let deleting = matches!(
                    operation.as_str(),
                    "provider_delete"
                        | "delete_provider"
                        | "service_provider_delete"
                        | "service_delete_provider"
                );
                if deleting {
                    if disk()? != self.original || read_disabled(&app.file)? != self.disabled {
                        return Err(CONFLICT);
                    }
                    let before = self.projected()?;
                    let release =
                        if matches!(operation.as_str(), "provider_delete" | "delete_provider") {
                            self.relay
                                .prepare_provider_release(&app.file, &before, &doc)?
                        } else {
                            None
                        };
                    let (raw, disabled) = self.render_projected(doc)?;
                    let cfg = Config::parse(&raw).map_err(|_| INVALID)?;
                    let side = app.file.with_extension("disabled-models.yaml");
                    let changed = disabled != self.disabled;
                    if changed {
                        write_disabled(&side, disabled.as_deref())?;
                    }
                    if save(&app.file, &raw).is_err() {
                        if changed {
                            write_disabled(&side, self.disabled.as_deref())?;
                        }
                        return Err(IO);
                    }
                    let released_relay = release.is_some();
                    if let Some(release) = release
                        && let Err(error) = self.relay.commit_provider_release(&app.file, release)
                    {
                        let restored = save(&app.file, &self.original);
                        let side_restored = if changed {
                            write_disabled(&side, self.disabled.as_deref())
                        } else {
                            Ok(())
                        };
                        restored.map_err(|_| IO)?;
                        side_restored?;
                        return Err(error);
                    }
                    self.original = raw;
                    self.disabled = disabled;
                    self.staged_disabled = None;
                    self.draft = None;
                    let deleted_auth = (
                        summary["auth_kind"]
                            .as_str()
                            .unwrap_or("api_key")
                            .to_owned(),
                        summary["provider_id"]
                            .as_str()
                            .map(|provider_id| {
                                providers::provider_account_refs(&before, provider_id)
                            })
                            .unwrap_or_default(),
                    );
                    self.invalidate_probes(&cfg);
                    self.publish(app, cfg);
                    app.provider_auth
                        .cleanup_deleted_provider(&deleted_auth.0, &deleted_auth.1);
                    if released_relay {
                        self.reset_disk_baseline(app, "relay_accounts");
                    }
                    summary["applied"] = true.into();
                } else {
                    self.stage_projected_with_app(Some(app), doc)?;
                }
                if let Some(token) = pending_token {
                    self.consume_pending_provider_key(session, &token);
                }
                let mut result = json!({"revision":self.rev});
                if summary.is_object() {
                    self.record_action_summary("providers_models", summary.clone());
                    let public = matches!(
                        operation.as_str(),
                        "provider_add"
                            | "add_provider"
                            | "provider_import_relay_key"
                            | "provider_select_relay_station"
                            | "service_provider_add"
                            | "service_add_provider"
                            | "model_add_many"
                            | "add_models"
                            | "model_import_service_catalog"
                            | "providers_import_selected"
                            | "provider_import_selected"
                            | "import_selected"
                            | "provider_delete"
                            | "delete_provider"
                            | "service_provider_delete"
                            | "service_delete_provider"
                    );
                    if public {
                        result["action_summary"] = summary;
                    }
                }
                result
            }
            "apply" => {
                if !self.revision_is_current(&p["revision"])
                    || !(p["domain"] == "providers_models"
                        || p["domains"] == json!(["providers_models"]))
                {
                    return Err(BAD);
                }
                self.commit_provider_draft_with_materialization(app, true)?;
                json!({"revision":self.rev,"applied":true,"status":"applied","completed_operations":u8::from(dirty),"pending_operations":0,"issues":[],"domains":["providers_models"]})
            }
            "reload" => {
                let s = disk()?;
                app.ensure_managed_workers_for_text(&s);
                let cfg = match Config::parse(&s) {
                    Ok(config) => config,
                    Err(_) => {
                        self.restore_committed_workers(app);
                        return Err(INVALID);
                    }
                };
                let disabled = read_disabled(&app.file)?;
                if let Err(error) = validate_disabled(disabled.as_deref()) {
                    self.restore_committed_workers(app);
                    return Err(error);
                }
                self.disabled = disabled;
                self.staged_disabled = None;
                self.original = s;
                self.draft = None;
                self.clear_pending_provider_keys(session);
                self.invalidate_probes(&cfg);
                self.publish(app, cfg);
                json!({"revision":self.rev})
            }
            _ => return Err(("unsupported_method", "Unsupported Core operation")),
        };
        if self.rev != revision {
            app.activity.publish(self.rev, method);
        }
        let mut result = result;
        if method == "staged" {
            self.relay.project(
                &app.file,
                method,
                &mut result,
                self.rev,
                None,
                Some(&app.relay_http),
                &app.settings,
            )?;
        }
        if matches!(method, "snapshot" | "staged") {
            self.clients.project(app, method, &mut result, self.rev)?;
            let target = if method == "snapshot" {
                &mut result["snapshot"]
            } else {
                &mut result
            };
            target["disk"] = self.disk_json(requested_disk_domains.as_deref());
        }
        Ok(result)
    }
    fn stage(&mut self, app: &App, s: String) -> Result<(), Failure> {
        app.ensure_managed_workers_for_text(&s);
        let config = match Config::parse(&s) {
            Ok(config) => config,
            Err(_) => {
                self.restore_committed_workers(app);
                return Err(INVALID);
            }
        };
        self.invalidate_probes(&config);
        self.draft = (s != self.original).then_some(s);
        self.advance_settings_revision(1);
        Ok(())
    }
    fn reload_service_config(&mut self, app: &App) -> Result<(), Failure> {
        if self.draft.is_some() {
            return Err((
                "unapplied_changes",
                "Apply or discard the configuration draft before reloading the service",
            ));
        }
        let raw = fs::read_to_string(&app.file).map_err(|_| IO)?;
        app.ensure_managed_workers_for_text(&raw);
        let cfg = match Config::parse(&raw) {
            Ok(config) => config,
            Err(_) => {
                self.restore_committed_workers(app);
                return Err(INVALID);
            }
        };
        let disabled = read_disabled(&app.file)?;
        if let Err(error) = validate_disabled(disabled.as_deref()) {
            self.restore_committed_workers(app);
            return Err(error);
        }
        self.disabled = disabled;
        self.original = raw;
        self.invalidate_probes(&cfg);
        self.publish(app, cfg);
        Ok(())
    }
    pub(crate) fn external_reload_blocked(&self) -> bool {
        self.draft.is_some()
            || self.staged_disabled.is_some()
            || self
                .runtime_draft
                .as_ref()
                .is_some_and(crate::runtime::Draft::dirty)
            || self.master_key_dirty()
            || self
                .language_draft
                .as_ref()
                .is_some_and(crate::language::Draft::dirty)
    }
    fn restore_committed_workers(&self, app: &App) {
        app.reconcile_managed_workers_for_text(&self.original);
    }
    fn publish(&mut self, app: &App, cfg: Config) {
        self.pending_probes.clear();
        self.probe_overlay.clear();
        self.publish_config(app, cfg);
    }
    fn publish_keep_probes(&mut self, app: &App, cfg: Config) {
        self.publish_config(app, cfg);
    }
    fn publish_config(&mut self, app: &App, mut cfg: Config) {
        cfg.set_runtime_config(&app.file);
        app.reconcile_managed_workers_for_document(&cfg.doc);
        *app.config.write().unwrap() = Arc::new(cfg);
        self.advance_settings_revision(1);
        self.base = self.rev;
        self.reset_disk_baseline(app, "providers_models");
    }
}

// Only newly introduced slots and newly used bindings require materialization.
// An unused, unresolved slot already on disk is not part of an ordinary edit.
fn required_immediate_relay_bindings(
    before: &Value,
    after: &Value,
) -> Vec<(String, providers::ProviderKeyRecord)> {
    let mut required = Vec::new();
    for (provider_name, provider) in after["providers"].as_object().into_iter().flatten() {
        for key in providers::provider_key_records(provider_name, provider) {
            if key.source["kind"] != "relay" || !key.value.trim().is_empty() {
                continue;
            }
            let previous = before["providers"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(name, _)| {
                    *name == provider_name || after["providers"].get(*name).is_none()
                })
                .find_map(|(name, provider)| {
                    providers::provider_key_records(name, provider)
                        .into_iter()
                        .find(|old| old.id == key.id && old.source == key.source)
                        .map(|old| (name, old))
                });
            let affected = previous.is_none_or(|(name, old)| {
                let previous_uses = immediate_relay_binding_uses(before, name, &old);
                immediate_relay_binding_uses(after, provider_name, &key)
                    .iter()
                    .any(|(id, enabled)| {
                        previous_uses
                            .get(id)
                            .is_none_or(|was_enabled| *enabled && !was_enabled)
                    })
            });
            if affected {
                required.push((provider_name.clone(), key));
            }
        }
    }
    required
}

fn immediate_relay_binding_uses(
    doc: &Value,
    provider_name: &str,
    key: &providers::ProviderKeyRecord,
) -> BTreeMap<String, bool> {
    let records = providers::provider_key_records(provider_name, &doc["providers"][provider_name]);
    doc["model_list"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, row)| {
            let info = &row["model_info"];
            if info["provider"] != provider_name || providers::unbound_model(info) {
                return None;
            }
            let id = providers::scalar_string(&info["x-young-router-provider-key-id"]);
            let name = providers::scalar_string(&info["api_key_name"]);
            let selected = records
                .iter()
                .find(|record| !id.trim().is_empty() && record.id == id.trim())
                .or_else(|| {
                    records
                        .iter()
                        .find(|record| !name.trim().is_empty() && record.name == name.trim())
                })?;
            if selected.id != key.id || selected.source != key.source {
                return None;
            }
            let id = providers::scalar_string(&info["id"]);
            let id = if id.trim().is_empty() {
                format!("route-{index}")
            } else {
                id.trim().to_owned()
            };
            Some((
                id,
                doc["providers"][provider_name]["enabled"] != false
                    && info["x-young-router-model-enabled"] != false
                    && row["enabled"] != false,
            ))
        })
        .collect()
}

fn materialize_immediate_relay_bindings(
    doc: &mut Value,
    required: &[(String, providers::ProviderKeyRecord)],
    credentials: &std::collections::HashMap<(String, String), String>,
) -> Result<(), Failure> {
    let failure = (
        "relay_binding_failed",
        "A linked relay binding could not be resolved locally",
    );
    for (provider_name, key) in required {
        let provider = &mut doc["providers"][provider_name];
        let mut selected = provider.clone();
        let slots = selected["x-young-router-relay-keys"]["slots"]
            .as_array_mut()
            .ok_or(failure)?;
        slots.retain(|slot| slot["id"] == key.id || slot["api_key_name"] == key.name);
        if slots.len() != 1 {
            return Err(failure);
        }
        let mut candidate = json!({"providers": {provider_name: selected}});
        providers::materialize_relay_bindings(&mut candidate, credentials, true)
            .map_err(|_| failure)?;
        let mut selected = candidate["providers"][provider_name].take();
        provider["api_keys"] = selected["api_keys"].take();
        provider["api_key"] = selected["api_key"].take();
        let updated = selected["x-young-router-relay-keys"]["slots"][0].take();
        let slot = provider["x-young-router-relay-keys"]["slots"]
            .as_array_mut()
            .and_then(|slots| {
                slots
                    .iter_mut()
                    .find(|slot| slot["id"] == key.id || slot["api_key_name"] == key.name)
            })
            .ok_or(failure)?;
        *slot = updated;
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ProviderEditJournalFile {
    path: std::path::PathBuf,
    baseline: Option<Vec<u8>>,
    next: Option<Vec<u8>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ProviderEditJournal {
    version: u8,
    files: Vec<ProviderEditJournalFile>,
}

impl ProviderEditJournal {
    fn path(config: &std::path::Path) -> Result<std::path::PathBuf, Failure> {
        std::path::absolute(config)
            .map(|path| path.with_extension("provider-edit.json"))
            .map_err(|_| IO)
    }

    fn begin(config: &std::path::Path, files: &[ProviderEditFile]) -> Result<Self, Failure> {
        use std::io::Write;
        let journal = Self {
            version: 1,
            files: files
                .iter()
                .map(|file| {
                    Ok(ProviderEditJournalFile {
                        path: std::path::absolute(&file.path).map_err(|_| IO)?,
                        baseline: file.baseline.clone(),
                        next: file.next.clone(),
                    })
                })
                .collect::<Result<_, Failure>>()?,
        };
        journal.validate(config)?;
        let path = Self::path(config)?;
        let parent = path.parent().ok_or(IO)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|_| IO)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| IO)?;
        }
        serde_json::to_writer(&mut temporary, &journal).map_err(|_| IO)?;
        temporary.flush().map_err(|_| IO)?;
        temporary.as_file().sync_all().map_err(|_| IO)?;
        // Never replace an unresolved transaction, including an interrupted
        // recovery. Both snapshots are private and durable before any removal.
        temporary.persist_noclobber(&path).map_err(|_| IO)?;
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| IO)?;
        Ok(journal)
    }

    fn validate(&self, config: &std::path::Path) -> Result<(), Failure> {
        let config = std::path::absolute(config).map_err(|_| IO)?;
        let side = config.with_extension("disabled-models.yaml");
        let journal = Self::path(&config)?;
        if self.version != 1
            || !(2..=4).contains(&self.files.len())
            || (self.files.len() == 4
                && self.files[1].path != crate::relay::data_path(&config, "relay-accounts.json"))
        {
            return Err(IO);
        }
        let main = self.files.last().ok_or(IO)?;
        if self.files[0].path != side
            || main.path != config
            || main.baseline.is_none()
            || main.next.is_none()
            || self.files.iter().enumerate().any(|(index, file)| {
                !file.path.is_absolute()
                    || file.path == journal
                    || self.files[..index]
                        .iter()
                        .any(|previous| previous.path == file.path)
            })
        {
            return Err(IO);
        }
        Ok(())
    }

    fn finish(config: &std::path::Path) -> Result<(), Failure> {
        let path = Self::path(config)?;
        fs::remove_file(&path).map_err(|_| IO)?;
        if let Some(parent) = path.parent() {
            let _ = fs::File::open(parent).and_then(|directory| directory.sync_all());
        }
        Ok(())
    }

    fn recover(config: &std::path::Path) -> Result<(), Failure> {
        let Some(bytes) = regular_file_bytes(&Self::path(config)?).map_err(|_| IO)? else {
            return Ok(());
        };
        let journal: Self = serde_json::from_slice(&bytes).map_err(|_| IO)?;
        journal.validate(config)?;
        let main = journal.files.last().ok_or(IO)?;
        let current = regular_file_bytes(&main.path).map_err(|_| IO)?;
        let committed = if current == main.next && main.next != main.baseline {
            true
        } else if current == main.baseline {
            false
        } else {
            // An external writer owns these bytes. Keep the recovery record
            // rather than replacing that edit with either historical version.
            return Err(CONFLICT);
        };
        let mut failure = None;
        for file in journal.files[..journal.files.len() - 1].iter().rev() {
            let restored = (|| {
                let current = regular_file_bytes(&file.path).map_err(|_| IO)?;
                let target = if committed {
                    &file.next
                } else {
                    &file.baseline
                };
                if &current == target {
                    return Ok(());
                }
                if current != file.baseline && current != file.next {
                    return Err(CONFLICT);
                }
                ProviderEditFile::prepare(file.path.clone(), current.as_deref(), target.as_deref())?
                    .commit()
            })();
            if let Err(error) = restored {
                // Restore every safe destination even if another was edited
                // externally. Keep the journal until recovery fully succeeds.
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Self::finish(config)
    }
}

// Prepared replacements keep both versions on the destination filesystem, so
// rollback does not depend on allocating or writing another temporary file
// after a later destination has failed. Never replace an intervening external
// edit while rolling back our own bytes.
struct ProviderEditFile {
    path: std::path::PathBuf,
    baseline: Option<Vec<u8>>,
    next: Option<Vec<u8>>,
    staged: Option<tempfile::NamedTempFile>,
    previous: Option<tempfile::NamedTempFile>,
    committed: bool,
}

impl ProviderEditFile {
    fn prepare(
        path: std::path::PathBuf,
        baseline: Option<&[u8]>,
        next: Option<&[u8]>,
    ) -> Result<Self, Failure> {
        let mut file = Self {
            path,
            baseline: baseline.map(<[u8]>::to_vec),
            next: next.map(<[u8]>::to_vec),
            staged: None,
            previous: None,
            committed: false,
        };
        file.check_baseline()?;
        if baseline != next {
            file.staged = next.map(|bytes| file.prepare_bytes(bytes)).transpose()?;
            file.previous = baseline
                .map(|bytes| file.prepare_bytes(bytes))
                .transpose()?;
        }
        Ok(file)
    }

    fn prepare_bytes(&self, bytes: &[u8]) -> Result<tempfile::NamedTempFile, Failure> {
        use std::io::Write;
        let parent = self.path.parent().ok_or(IO)?;
        crate::runtime_store::create_private_dir(parent).map_err(|_| IO)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|_| IO)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| IO)?;
        }
        temporary.write_all(bytes).map_err(|_| IO)?;
        temporary.as_file().sync_all().map_err(|_| IO)?;
        Ok(temporary)
    }

    fn check_baseline(&self) -> Result<(), Failure> {
        if regular_file_bytes(&self.path).map_err(|_| IO)? == self.baseline {
            Ok(())
        } else {
            Err(CONFLICT)
        }
    }

    fn commit(&mut self) -> Result<(), Failure> {
        self.check_baseline()?;
        if self.baseline == self.next {
            return Ok(());
        }
        if let Some(temporary) = self.staged.take() {
            temporary.persist(&self.path).map_err(|_| IO)?;
        } else {
            fs::remove_file(&self.path).map_err(|_| IO)?;
        }
        self.committed = true;
        self.sync_parent();
        Ok(())
    }

    fn commit_all(config: &std::path::Path, files: &mut [Self]) -> Result<(), Failure> {
        for file in files.iter() {
            file.check_baseline()?;
        }
        ProviderEditJournal::begin(config, files)?;
        let committed = (|| {
            let (main, companions) = files.split_last_mut().ok_or(IO)?;
            for (_index, file) in companions.iter_mut().enumerate() {
                file.commit()?;
                #[cfg(test)]
                provider_edit_test_hook("committed", _index, &file.path)?;
            }
            // The main file is the commit point. Do not advance it if an
            // external writer has replaced a companion we already staged.
            for file in companions {
                if regular_file_bytes(&file.path).map_err(|_| IO)? != file.next {
                    return Err(CONFLICT);
                }
            }
            main.commit()?;
            ProviderEditJournal::finish(config)
        })();
        if let Err(error) = committed {
            let rollback = Self::rollback_all(files);
            if rollback.is_ok() {
                let _ = ProviderEditJournal::finish(config);
            }
            return Err(rollback.err().unwrap_or(error));
        }
        Ok(())
    }

    fn rollback_all(files: &mut [Self]) -> Result<(), Failure> {
        let mut failure = None;
        for file in files.iter_mut().rev() {
            if let Err(error) = file.rollback() {
                // A conflict on one destination must not prevent restoring the
                // other files that still contain exactly our committed bytes.
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn rollback(&mut self) -> Result<(), Failure> {
        if !self.committed {
            return Ok(());
        }
        if regular_file_bytes(&self.path).map_err(|_| IO)? != self.next {
            return Err(CONFLICT);
        }
        if let Some(temporary) = self.previous.take() {
            temporary.persist(&self.path).map_err(|_| IO)?;
        } else {
            fs::remove_file(&self.path).map_err(|_| IO)?;
        }
        self.committed = false;
        self.sync_parent();
        Ok(())
    }

    fn sync_parent(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = fs::File::open(parent).and_then(|directory| directory.sync_all());
        }
    }
}

pub(crate) fn revision_covers(revision: Option<u64>, current: u64, settings_revision: u64) -> bool {
    revision == Some(current)
        || revision.is_some_and(|revision| revision >= settings_revision && revision <= current)
}
pub fn read_disabled(path: &std::path::Path) -> Result<Option<String>, Failure> {
    // Startup calls this before Core loads its metadata or starts serving. The
    // main document is unchanged by recovery; only its companion files move.
    ProviderEditJournal::recover(path)?;
    let path = path.with_extension("disabled-models.yaml");
    if path.is_symlink() {
        return Err(IO);
    }
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(IO),
    }
}
fn write_disabled(path: &std::path::Path, raw: Option<&str>) -> Result<(), Failure> {
    match raw {
        Some(s) => save(path, s).map_err(|_| IO),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(IO),
        },
    }
}
pub fn validate_disabled(raw: Option<&str>) -> Result<(), Failure> {
    let Some(raw) = raw else { return Ok(()) };
    let v: Value = serde_yaml::from_str(raw).map_err(|_| INVALID)?;
    if v.get("model_list").is_some()
        || v["disabled_model_list"].as_array().is_none_or(|rows| {
            rows.iter().any(|row| {
                !row["model_name"].is_string() || !row["litellm_params"]["model"].is_string()
            })
        })
    {
        return Err(INVALID);
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static PROVIDER_EDIT_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str, usize, &std::path::Path) -> Result<(), Failure>>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn provider_edit_test_hook(
    phase: &str,
    index: usize,
    path: &std::path::Path,
) -> Result<(), Failure> {
    PROVIDER_EDIT_TEST_HOOK.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .map_or(Ok(()), |hook| hook(phase, index, path))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_edit_detects_a_companion_changed_after_its_commit() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("router.yaml");
        let side = config.with_extension("disabled-models.yaml");
        fs::write(&config, b"old main").unwrap();
        fs::write(&side, b"old side").unwrap();
        let mut files = vec![
            ProviderEditFile::prepare(side.clone(), Some(b"old side"), Some(b"new side")).unwrap(),
            ProviderEditFile::prepare(config.clone(), Some(b"old main"), Some(b"new main"))
                .unwrap(),
        ];
        PROVIDER_EDIT_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|phase, index, path| {
                if phase == "committed" && index == 0 {
                    fs::write(path, b"external side").unwrap();
                }
                Ok(())
            }));
        });
        let result = ProviderEditFile::commit_all(&config, &mut files);
        PROVIDER_EDIT_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(result, Err(CONFLICT));
        assert_eq!(fs::read(&side).unwrap(), b"external side");
        assert_eq!(fs::read(&config).unwrap(), b"old main");
        assert!(ProviderEditJournal::path(&config).unwrap().exists());
    }

    #[test]
    fn provider_edit_rollback_attempts_all_safe_restorations_after_a_failure() {
        for unreadable in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut files: Vec<_> = (0..3)
                .map(|index| {
                    let path = root.path().join(index.to_string());
                    fs::write(&path, b"before").unwrap();
                    ProviderEditFile::prepare(path, Some(b"before"), Some(b"after")).unwrap()
                })
                .collect();
            for file in &mut files {
                file.commit().unwrap();
            }
            if unreadable {
                fs::remove_file(&files[1].path).unwrap();
                fs::create_dir(&files[1].path).unwrap();
            } else {
                fs::write(&files[1].path, b"external edit").unwrap();
            }
            let error = ProviderEditFile::rollback_all(&mut files).unwrap_err();
            assert_eq!(error, if unreadable { IO } else { CONFLICT });
            assert_eq!(fs::read(&files[0].path).unwrap(), b"before");
            assert_eq!(fs::read(&files[2].path).unwrap(), b"before");
            assert!(!files[0].committed);
            assert!(!files[2].committed);
            if unreadable {
                assert!(files[1].path.is_dir());
            } else {
                assert_eq!(fs::read(&files[1].path).unwrap(), b"external edit");
            }
        }
    }

    #[test]
    fn provider_edit_interruption_child() {
        let Some(root) = std::env::var_os("YOUNG_ROUTER_PROVIDER_EDIT_TEST_ROOT") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let config = root.join("router.yaml");
        let side = config.with_extension("disabled-models.yaml");
        let original = fs::read_to_string(&config).unwrap();
        let disabled = read_disabled(&config).unwrap();
        let core = Core::new(original.clone(), disabled.clone());
        let mut doc = core.projected().unwrap();
        providers::dispatch(
            &mut doc,
            &json!({"type":"model.patch","payload":{
                "provider_id":"Demo","model_id":"abcdef01","changes":{"enabled":true}
            }}),
            None,
        )
        .unwrap();
        let (raw, next_disabled) = core.render_projected(doc).unwrap();
        assert!(next_disabled.is_none());
        let metadata = root.join("core-state.json");
        let mut files = vec![
            ProviderEditFile::prepare(side, disabled.as_deref().map(str::as_bytes), None).unwrap(),
            ProviderEditFile::prepare(
                metadata,
                Some(br#"{"version":1,"revision":0}"#),
                Some(br#"{"version":1,"revision":1}"#),
            )
            .unwrap(),
            ProviderEditFile::prepare(
                config.clone(),
                Some(original.as_bytes()),
                Some(raw.as_bytes()),
            )
            .unwrap(),
        ];
        let interrupt: usize = std::env::var("YOUNG_ROUTER_PROVIDER_EDIT_TEST_STEP")
            .unwrap()
            .parse()
            .unwrap();
        ProviderEditJournal::begin(&config, &files).unwrap();
        if interrupt == 0 {
            std::process::exit(77);
        }
        for (index, file) in files.iter_mut().enumerate() {
            file.commit().unwrap();
            if interrupt == index + 1 {
                std::process::exit(77);
            }
        }
        ProviderEditJournal::finish(&config).unwrap();
        std::process::exit(77);
    }

    #[test]
    fn interrupted_provider_edits_recover_disabled_routes_and_metadata() {
        for step in 0..=4 {
            let root = tempfile::tempdir().unwrap();
            let config = root.path().join("router.yaml");
            fs::write(&config, "providers:\n  Demo:\n    api_base: http://127.0.0.1:9/v1\n    api_keys: [{name: Main, value: fixture}]\nmodel_list: []\n").unwrap();
            fs::write(
                config.with_extension("disabled-models.yaml"),
                r#"disabled_model_list:
  - model_name: Public
    litellm_params: {model: openai/actual}
    model_info: {id: abcdef01, provider: Demo, api_key_name: Main}
"#,
            )
            .unwrap();
            fs::write(
                root.path().join("core-state.json"),
                br#"{"version":1,"revision":0}"#,
            )
            .unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "core::tests::provider_edit_interruption_child",
                    "--nocapture",
                ])
                .env("YOUNG_ROUTER_PROVIDER_EDIT_TEST_ROOT", root.path())
                .env("YOUNG_ROUTER_PROVIDER_EDIT_TEST_STEP", step.to_string())
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(77), "step {step}");
            let before = fs::read_to_string(&config).unwrap();
            let disabled = read_disabled(&config).unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), before);
            let core = Core::new(before.clone(), disabled);
            assert_eq!(
                core.projected().unwrap()["model_list"]
                    .as_array()
                    .unwrap()
                    .len(),
                1,
                "step {step}"
            );
            assert_eq!(
                Config::parse(&before).unwrap().routes.len(),
                usize::from(step >= 3)
            );
            let metadata: Value =
                serde_json::from_slice(&fs::read(root.path().join("core-state.json")).unwrap())
                    .unwrap();
            assert_eq!(metadata["revision"], u64::from(step >= 3));
            assert!(!ProviderEditJournal::path(&config).unwrap().exists());
            assert_eq!(read_disabled(&config).unwrap(), core.disabled);
        }
    }

    #[test]
    fn probe_invalidation_preserves_derived_labels_but_rejects_changed_inputs() {
        let baseline = json!({
            "general_settings":{"master_key":"fixture"},
            "providers":{"fixture":{"api_base":"http://127.0.0.1:9/v1",
                "api_keys":[{"name":"Main","value":"fixture-key"}]}},
            "model_list":[
                {"model_name":"Public","litellm_params":{"model":"openai/actual"},
                    "model_info":{"id":"abcdef01","provider":"fixture","api_key_name":"Main","max_input_tokens":32768}},
                {"model_name":"Public","litellm_params":{"model":"openai/actual"},
                    "model_info":{"id":"abcdef02","provider":"fixture","api_key_name":"Main","max_input_tokens":16384}}
            ]
        });
        for (pointer, value) in [
            (
                "/providers/fixture/api_base",
                json!("http://127.0.0.1:8/v1"),
            ),
            (
                "/providers/fixture/api_keys/0/value",
                json!("fixture-new-key"),
            ),
            ("/providers/fixture/enabled", json!(false)),
            (
                "/model_list/0/litellm_params/model",
                json!("openai/changed"),
            ),
            (
                "/model_list/0/litellm_params/mode",
                json!("image_generation"),
            ),
            ("/model_list/0/model_name", json!("Renamed")),
            ("/model_list/0/model_info/id", json!("abcdef03")),
            (
                "/model_list/0/model_info/upstream_url_surface",
                json!("openai/responses"),
            ),
            (
                "/model_list/0/model_info/upstream_protocol_mode",
                json!("fixed"),
            ),
            (
                "/model_list/0/model_info/reference_fingerprint",
                json!({"model":"actual","values":{}}),
            ),
            (
                "/model_list/0/model_info/precision_reference",
                json!({"fingerprint":{"cells":{"fixture":1}}}),
            ),
            (
                "/model_list/0/model_info/extra_headers",
                json!({"x-upstream-header":"changed"}),
            ),
            ("/model_list/0/model_info/max_input_tokens", json!(65536)),
            ("/model_list/1/model_info/max_input_tokens", json!(8192)),
        ] {
            let mut core = Core::new(serde_yaml::to_string(&baseline).unwrap(), None);
            let result = json!({"available":true,"detail":"fixture-completed"});
            core.probe_overlay.insert("abcdef01".into(), result.clone());
            let pending = core.begin_probe("abcdef01");
            let mut normalized = baseline.clone();
            providers::rebuild_route_keys(&mut normalized);
            let config = Config::parse(&serde_yaml::to_string(&normalized).unwrap()).unwrap();
            core.invalidate_probes(&config);
            assert!(
                core.probe_current("abcdef01", pending),
                "normalization before {pointer}"
            );
            assert_eq!(core.probe_overlay.get("abcdef01"), Some(&result));
            // Set a new field as well as replacing existing fields without
            // normalizing any unrelated model metadata for this test.
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            normalized.pointer_mut(parent).unwrap()[field] = value;
            let config = Config::parse(&serde_yaml::to_string(&normalized).unwrap()).unwrap();
            core.invalidate_probes(&config);
            assert!(!core.probe_current("abcdef01", pending), "{pointer}");
            assert!(!core.probe_overlay.contains_key("abcdef01"), "{pointer}");
        }
    }

    #[test]
    fn a_legacy_route_key_that_changes_the_resolved_endpoint_invalidates_the_probe() {
        let mut document = json!({
            "general_settings":{"master_key":"fixture"},"providers":{},
            "model_list":[{"model_name":"Public","litellm_params":{"model":"openai/actual"},
                "model_info":{"id":"abcdef01","route_key":"host=os.environ"}}]
        });
        let mut core = Core::new(serde_yaml::to_string(&document).unwrap(), None);
        assert!(core.probe_config().unwrap().routes[0].base.is_empty());
        let pending = core.begin_probe("abcdef01");
        providers::rebuild_route_keys(&mut document);
        let config = Config::parse(&serde_yaml::to_string(&document).unwrap()).unwrap();
        assert!(!config.routes[0].base.is_empty());
        core.invalidate_probes(&config);
        assert!(!core.probe_current("abcdef01", pending));
    }

    #[test]
    fn scheduling_and_presentation_edits_keep_the_probe_and_its_result() {
        let mut doc = json!({
            "general_settings":{"master_key":"fixture"},
            "providers":{"fixture":{"api_base":"http://127.0.0.1:9/v1",
                "api_keys":[{"name":"Main","value":"fixture-key"}]}},
            "model_list":[{"model_name":"Public",
                "litellm_params":{"model":"openai/actual"},
                "model_info":{"id":"abcdef01","provider":"fixture",
                    "api_key_name":"Main","max_input_tokens":32768}}]
        });
        let mut core = Core::new(serde_yaml::to_string(&doc).unwrap(), None);
        let result = json!({"available":true,"detail":"fixture-completed"});
        core.probe_overlay.insert("abcdef01".into(), result.clone());
        let pending = core.begin_probe("abcdef01");
        for (pointer, value) in [
            ("/model_list/0/model_info/order", json!(0.07)),
            ("/model_list/0/litellm_params/order", json!(0.07)),
            ("/model_list/0/model_info/effective_order", json!(0.07)),
            (
                "/model_list/0/model_info/x-young-router-manual-order",
                json!(0.2),
            ),
            (
                "/model_list/0/model_info/x-young-router-order-mode",
                json!("relay_multiplier"),
            ),
            ("/model_list/0/model_info/max_concurrency", json!(32)),
            ("/model_list/0/model_info/remark", json!("note")),
            ("/model_list/0/model_info/credit_multiplier", json!(0.07)),
            ("/model_list/0/model_info/enabled", json!(true)),
        ] {
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            doc.pointer_mut(parent).unwrap()[field] = value;
            let config = Config::parse(&serde_yaml::to_string(&doc).unwrap()).unwrap();
            core.invalidate_probes(&config);
            assert!(core.probe_current("abcdef01", pending), "{pointer}");
            assert_eq!(
                core.probe_overlay.get("abcdef01"),
                Some(&result),
                "{pointer}"
            );
        }
    }

    #[test]
    fn pending_wizard_credentials_expire_without_becoming_a_provider_draft() {
        let mut core = Core::new("providers: {}\nmodel_list: []\n".into(), None);
        for (session, token) in [("owner", "wizard-fixture"), ("other", "other-wizard")] {
            core.pending_provider_keys.push(PendingProviderKey {
                token: token.into(),
                session: session.into(),
                values: vec![("Main".into(), "fixture".into())],
                expires_at: std::time::Instant::now() + PENDING_PROVIDER_KEY_TTL,
            });
        }
        assert!(core.require_clean_provider_edit().is_ok());
        assert!(!core.domain_dirty("providers_models"));
        assert_eq!(
            core.pending_provider_credential("owner", "wizard-fixture", Some("Main"))
                .unwrap()
                .as_deref(),
            Some("fixture")
        );
        assert_eq!(
            core.pending_provider_credential("other", "wizard-fixture", Some("Main")),
            Err(SECRET_INVALID)
        );
        assert_eq!(
            core.pending_provider_create_value("other", "wizard-fixture"),
            Err(SECRET_INVALID)
        );
        assert_eq!(
            core.discard_pending_provider_key("other", "wizard-fixture"),
            Err(SECRET_INVALID)
        );
        assert_eq!(core.pending_provider_keys.len(), 2);
        core.pending_provider_keys[0].expires_at = std::time::Instant::now();
        assert!(
            core.pending_provider_credential("owner", "wizard-fixture", Some("Main"))
                .unwrap()
                .is_none()
        );
        assert!(
            core.pending_provider_create_value("owner", "wizard-fixture")
                .unwrap()
                .is_none()
        );
        core.expire_pending_provider_keys();
        assert_eq!(core.pending_provider_keys.len(), 1);
        assert_eq!(
            core.pending_provider_create_value("other", "other-wizard")
                .unwrap()
                .as_deref(),
            Some("fixture")
        );
        assert_eq!(
            PENDING_PROVIDER_KEY_TTL,
            std::time::Duration::from_secs(600)
        );
        for (action, expected) in [
            (
                json!({"payload":{"pending_api_key":"wizard-fixture"}}),
                Ok(Some("wizard-fixture".into())),
            ),
            (
                json!({"payload":{"provider":{"pending_api_key":"wizard-fixture"}}}),
                Ok(Some("wizard-fixture".into())),
            ),
            (json!({"payload":{}}), Ok(None)),
            (
                json!({"payload":{"pending_api_key":""}}),
                Err(("domain_error", "The staged API key is unavailable")),
            ),
            (
                json!({"payload":{"pending_api_key":null}}),
                Err(("domain_error", "The staged API key is unavailable")),
            ),
        ] {
            assert_eq!(pending_provider_token(&action), expected);
        }
        core.discard_session("owner");
        assert_eq!(core.pending_provider_keys.len(), 1);
        core.discard_session("other");
        assert!(core.pending_provider_keys.is_empty());
        assert!(core.require_clean_provider_edit().is_ok());
    }

    #[test]
    fn immediate_materialization_resolves_only_a_newly_used_slot() {
        let before = json!({
            "providers":{"Relay":{"api_base":"http://127.0.0.1:9/v1","api_keys":[{"name":"Main","value":"fixture-main"}],
                "x-young-router-relay-keys":{"version":1,"slots":[
                    {"id":"chosen","api_key_name":"Chosen","source":{"kind":"relay","station_id":"station","account_id":"account","resource_id":"newapi-21"}},
                    {"id":"unused","api_key_name":"Unused","source":{"kind":"relay","station_id":"station","account_id":"account","resource_id":"newapi-22"}}
                ]}}},
            "model_list":[{"model_name":"Public","litellm_params":{"model":"openai/actual"},"model_info":{"id":"abcdef01","provider":"Relay","api_key_name":"Main"}}]
        });
        assert!(required_immediate_relay_bindings(&before, &before).is_empty());
        let mut after = before.clone();
        after["model_list"][0]["model_info"]["api_key_name"] = "Chosen".into();
        after["model_list"][0]["model_info"]["x-young-router-provider-key-id"] = "chosen".into();
        let required = required_immediate_relay_bindings(&before, &after);
        assert_eq!(required.len(), 1);
        assert_eq!(required[0].1.id, "chosen");
        let unresolved = after.clone();
        assert!(
            materialize_immediate_relay_bindings(&mut after, &required, &Default::default())
                .is_err()
        );
        assert_eq!(after, unresolved);
        let credentials = std::collections::HashMap::from([
            (
                ("account".into(), "newapi-21".into()),
                "fixture-chosen".into(),
            ),
            (
                ("account".into(), "newapi-22".into()),
                "fixture-unused".into(),
            ),
        ]);
        materialize_immediate_relay_bindings(&mut after, &required, &credentials).unwrap();
        let records = providers::provider_key_records("Relay", &after["providers"]["Relay"]);
        assert!(
            records
                .iter()
                .any(|key| key.id == "chosen" && key.value == "fixture-chosen")
        );
        assert!(
            records
                .iter()
                .any(|key| key.id == "unused" && key.value.is_empty())
        );
        assert_eq!(
            after["providers"]["Relay"]["x-young-router-relay-keys"],
            before["providers"]["Relay"]["x-young-router-relay-keys"]
        );
    }

    #[test]
    fn cached_snapshot_tracks_head_and_returns_an_isolated_value() {
        let cached = CachedSnapshot {
            result: json!({
                "snapshot": {
                    "revision": 3,
                    "projected_revision": 3,
                    "domains": {"runtime": {"state": "before"}}
                }
            }),
            projected_revision: 3,
        };
        assert!(cached.fallback_if_current(4).is_none());
        assert_eq!(
            cached.fallback_if_current(3).unwrap()["snapshot"]["revision"],
            3
        );
        let mut first = cached.fallback(5);
        assert_eq!(first["snapshot"]["revision"], 5);
        assert_eq!(first["snapshot"]["projected_revision"], 3);
        first["snapshot"]["domains"]["runtime"]["state"] = json!("caller edit");

        let second = cached.fallback(6);
        assert_eq!(second["snapshot"]["revision"], 6);
        assert_eq!(second["snapshot"]["projected_revision"], 3);
        assert_eq!(second["snapshot"]["domains"]["runtime"]["state"], "before");
    }

    #[test]
    fn revision_helpers_mirror_the_head_atomic() {
        let mut core = Core::new("providers: {}\nmodel_list: []\n".to_owned(), None);
        let head = core.head_revision();
        assert_eq!(head.load(Ordering::Acquire), 0);
        assert_eq!(core.advance_projection_revision(), 1);
        assert_eq!(head.load(Ordering::Acquire), 1);
        assert_eq!(core.advance_settings_revision(2), 3);
        assert_eq!(head.load(Ordering::Acquire), 3);
    }

    #[test]
    fn poisoned_core_lock_recovers_snapshot_and_write_state() {
        let lock = CoreLock::new(Core::new(
            "providers: {}\nmodel_list: []\n".to_owned(),
            None,
        ));
        let head = lock.lock().unwrap().head_revision();
        let before = lock.lock().unwrap().projected().unwrap();

        let panic = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut core = lock.lock().unwrap();
                    // Simulate a panic between a revision mutation and its
                    // atomic-head publish.
                    core.rev = core.rev.saturating_add(1);
                    panic!("induced panic while holding the Core lock");
                })
                .join()
        });
        assert!(panic.is_err());
        assert_eq!(head.load(Ordering::Acquire), 0);

        let mut core = lock.try_lock().expect("poisoned Core lock must recover");
        assert_eq!(core.rev, 1);
        assert_eq!(head.load(Ordering::Acquire), 1);
        assert_eq!(core.projected().unwrap(), before);
        assert!(matches!(
            lock.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));

        let mut document = core.projected().unwrap();
        document["providers"]["after_poison"] = json!({});
        core.stage_projected(document).unwrap();
        assert_eq!(core.rev, 2);
        assert_eq!(head.load(Ordering::Acquire), 2);
        assert!(
            core.projected().unwrap()["providers"]
                .get("after_poison")
                .is_some()
        );
        drop(core);

        let panic = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _core = lock.lock().unwrap();
                    panic!("induced panic before blocking Core acquisition");
                })
                .join()
        });
        assert!(panic.is_err());
        let mut core = lock.lock().expect("poisoned Core lock must recover");
        assert_eq!(core.advance_projection_revision(), 3);
        assert_eq!(head.load(Ordering::Acquire), 3);
    }

    #[test]
    fn launch_background_state_file_resolution_matches_original_expanduser_rules() {
        use std::ffi::OsString;
        use std::path::{Path, PathBuf};

        let runtime = Path::new("/var/lib/young-router/.litellm-runtime");
        let home = Some(OsString::from("/home/person/"));
        assert_eq!(
            launch_background_state_path_with(runtime, None, home.clone()),
            runtime.join("launch-background.enabled")
        );
        assert_eq!(
            launch_background_state_path_with(runtime, Some(OsString::new()), home.clone()),
            PathBuf::from(".")
        );
        assert_eq!(
            launch_background_state_path_with(
                runtime,
                Some(OsString::from("relative/state.enabled")),
                home.clone(),
            ),
            PathBuf::from("relative/state.enabled")
        );
        assert_eq!(
            launch_background_state_path_with(runtime, Some(OsString::from("~")), home.clone()),
            PathBuf::from("/home/person")
        );
        assert_eq!(
            launch_background_state_path_with(
                runtime,
                Some(OsString::from("~/state.enabled")),
                home.clone(),
            ),
            PathBuf::from("/home/person/state.enabled")
        );
        assert_eq!(
            launch_background_state_path_with(Path::new("~/runtime"), None, home.clone(),),
            PathBuf::from("/home/person/runtime/launch-background.enabled")
        );
        assert_eq!(
            launch_background_state_path_with(
                runtime,
                Some(OsString::from("$HOME/state.enabled")),
                home,
            ),
            PathBuf::from("$HOME/state.enabled")
        );
        assert_eq!(
            launch_background_state_path_with(
                runtime,
                Some(OsString::from("~")),
                Some(OsString::new()),
            ),
            PathBuf::from("/")
        );
        assert_eq!(
            launch_background_state_path_with(
                runtime,
                Some(OsString::from("~/state.enabled")),
                Some(OsString::new()),
            ),
            PathBuf::from("/state.enabled")
        );
        let unknown = "~young-router-no-such-user/state.enabled";
        assert_eq!(
            launch_background_state_path_with(runtime, Some(OsString::from(unknown)), None),
            PathBuf::from(unknown)
        );
    }

    #[test]
    fn core_master_key_uses_environment_bound_by_local_runtimes() {
        crate::config::bind_runtime_environment([(
            "YR_CORE_BOUND_MASTER_KEY_4F2A".to_owned(),
            "sk-runtime-bound".to_owned(),
        )]);
        let core = Core::new(
            "providers: {}\nmodel_list: []\ngeneral_settings:\n  master_key: os.environ/YR_CORE_BOUND_MASTER_KEY_4F2A\n"
                .to_owned(),
            None,
        );
        assert_eq!(core.master_key().unwrap(), "sk-runtime-bound");
    }

    #[test]
    fn disk_record_advances_once_per_new_identity_and_classifies_dirty_drafts() {
        let mut record = DiskRecord::default();
        assert_eq!(
            record.observe("a".into(), false, false),
            DiskObservation::Unchanged
        );
        assert_eq!(record.generation, 0);
        assert!(!record.changed);
        assert!(!record.keep_draft);

        assert_eq!(
            record.observe("b".into(), true, true),
            DiskObservation::Dirty
        );
        assert_eq!(record.generation, 1);
        assert!(record.changed);
        assert!(!record.keep_draft);

        assert_eq!(
            record.observe("b".into(), true, true),
            DiskObservation::Dirty
        );
        assert_eq!(record.generation, 1);

        assert_eq!(
            record.observe("c".into(), true, true),
            DiskObservation::Dirty
        );
        assert_eq!(record.generation, 2);
        assert!(record.changed);
        assert!(!record.keep_draft);

        record.accept_baseline(Some("c".into()));
        assert_eq!(record.generation, 2);
        assert!(!record.changed);
        assert!(!record.keep_draft);

        assert_eq!(
            record.observe("d".into(), true, false),
            DiskObservation::Reload
        );
        assert_eq!(record.generation, 3);
        assert!(record.changed);
        assert!(!record.keep_draft);

        assert_eq!(
            record.observe("d".into(), true, false),
            DiskObservation::Reload
        );
        assert_eq!(record.generation, 3);
        assert!(!record.keep_draft);

        assert_eq!(
            record.observe("c".into(), false, false),
            DiskObservation::Unchanged
        );
        assert_eq!(record.generation, 3);
        assert!(!record.changed);
        assert!(!record.keep_draft);
    }

    #[test]
    fn requested_domains_validate_and_canonicalize_like_the_original_core() {
        let domains = Core::requested_domains(&json!({
            "domains": ["runtime-settings", "runtime_settings", "runtime", "relay-accounts"]
        }))
        .unwrap();
        assert_eq!(domains, ["runtime", "relay_accounts"]);
        assert_eq!(
            Core::requested_domains(&json!({"domains": []}))
                .unwrap_err()
                .0,
            "invalid_domain"
        );
        assert_eq!(
            Core::requested_domains(&json!({"domains": ["unknown"]}))
                .unwrap_err()
                .0,
            "invalid_domain"
        );
    }
}

