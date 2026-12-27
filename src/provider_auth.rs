//! Core-owned ChatGPT device-code profiles for login-backed providers.
use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const AUTH: &str = "https://auth.openai.com";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const DEVICE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const VERIFY_URL: &str = "https://auth.openai.com/codex/device";
const OAUTH_USER_AGENT: &str = "litellm/1.115.0";
const AUTH_META: &str = "x-young-router-provider-auth";
pub(crate) const MARKER: &str = "young-router-auth:";

pub(crate) fn trusted_endpoint(base: &str) -> bool {
    reqwest::Url::parse(base).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("chatgpt.com")
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path().trim_end_matches('/') == "/backend-api/codex"
    })
}

#[derive(Clone)]
struct Attempt {
    state: Value,
    live: bool,
}
#[derive(Default)]
struct State {
    attempts: HashMap<String, Attempt>,
    generations: HashMap<String, u64>,
}

#[derive(Clone)]
pub struct Runtime {
    root: PathBuf,
    client: reqwest::Client,
    state: Arc<Mutex<State>>,
    refresh_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    refresh_failed_at: Arc<Mutex<HashMap<String, Instant>>>,
    refresh_settled: Arc<Mutex<HashMap<String, Value>>>,
    device_url: String,
    device_poll_url: String,
    token_url: String,
    verify_url: String,
}

fn valid_ref(value: &str) -> bool {
    let value = value.trim();
    value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}
fn validated_ref(value: &str) -> Result<String> {
    let value = value.trim();
    ensure!(valid_ref(value), "Provider credential reference is invalid");
    Ok(value.to_owned())
}
pub(crate) fn selected_account_ref(payload: &Value) -> Option<&str> {
    payload
        .get("account_ref")
        .or_else(|| payload.get("credential_ref"))?
        .as_str()
        .map(str::trim)
        .filter(|reference| !reference.is_empty())
}
fn profile(root: &Path, reference: &str) -> Result<PathBuf> {
    let reference = validated_ref(reference)?;
    Ok(root.join(format!("{reference}.json")))
}
fn chatgpt_account_root(root: &Path, reference: &str) -> Result<PathBuf> {
    let reference = validated_ref(reference)?;
    let root = root.join("chatgpt");
    Ok(if reference == "chatgpt-account" {
        root
    } else {
        root.join(reference)
    })
}
fn chatgpt_auth_path(root: &Path, reference: &str) -> Result<PathBuf> {
    Ok(chatgpt_account_root(root, reference)?.join("auth.json"))
}
fn read_json(path: &Path) -> Result<Option<Value>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let value: Value = serde_json::from_slice(&bytes)?;
    ensure!(value.is_object(), "Core state must be a JSON object");
    Ok(Some(value))
}
fn profile_kind_conflicts(record: &Value, kind: &str) -> bool {
    match record.get("kind") {
        None | Some(Value::Null) => false,
        Some(record_kind) => record_kind.as_str() != Some(kind),
    }
}
fn secure_chatgpt_auth_file(root: &Path, reference: &str, create: bool) -> Result<PathBuf> {
    let account = chatgpt_account_root(root, reference)?;
    let details = match std::fs::symlink_metadata(&account) {
        Ok(details) => Some(details),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if details
        .as_ref()
        .is_some_and(|details| details.file_type().is_symlink() || !details.is_dir())
    {
        return Err(anyhow!("ChatGPT account directory is invalid"));
    }
    if create && details.is_none() {
        std::fs::create_dir_all(&account)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&account, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    let path = account.join("auth.json");
    let details = match std::fs::symlink_metadata(&path) {
        Ok(details) => Some(details),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if details.is_none() && create {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(b"{}\n")?;
                file.sync_all()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let details = match std::fs::symlink_metadata(&path) {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => return Ok(path),
        Err(error) => return Err(error.into()),
    };
    if details.file_type().is_symlink() || !details.is_file() {
        return Err(anyhow!("ChatGPT auth file is invalid"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| anyhow!("ChatGPT auth file permissions are invalid"))?;
    }
    Ok(path)
}
fn write_private(path: &Path, value: &Value) -> Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("invalid credential path"))?;
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(serde_json::to_string(value)?.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}
fn safe_error(value: &str) -> String {
    static TOKEN: OnceLock<regex::Regex> = OnceLock::new();
    let token = TOKEN
        .get_or_init(|| regex::Regex::new(r"(?i)sk-(?:ant-|proj-)?[A-Za-z0-9_.:-]{8,}").unwrap());
    let normalized = value.replace(['\r', '\n'], " ");
    let normalized = token.replace_all(normalized.trim(), "credential");
    normalized.chars().take(160).collect()
}
fn jwt_claims(token: &str) -> Value {
    use base64::Engine;
    if !token.contains('.') {
        return Value::Null;
    }
    token
        .split('.')
        .nth(1)
        .and_then(|part| {
            let trimmed = part.trim_end_matches('=');
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(trimmed)
                .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(part))
                .ok()
        })
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or(Value::Null)
}
fn account_identity(auth: &Value) -> String {
    let token = auth["id_token"].as_str().unwrap_or_default();
    if token.matches('.').count() < 2 {
        return String::new();
    }
    let value = jwt_claims(token)["email"].clone();
    let Some(email) = value.as_str().map(str::trim) else {
        return String::new();
    };
    if email.is_empty()
        || email.chars().count() > 320
        || !email.contains('@')
        || email
            .chars()
            .any(|character| character < ' ' || character == '\x7f')
    {
        return String::new();
    }
    email.to_owned()
}
fn explicit_account_id(auth: &Value) -> Option<String> {
    auth["account_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
fn python_token_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}
fn derived_account_id(auth: &Value) -> Option<String> {
    let selected = if python_token_truthy(auth.get("id_token")) {
        auth.get("id_token")
    } else {
        auth.get("access_token")
    }?;
    jwt_claims(selected.as_str()?)["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
fn account_id(auth: &Value) -> Option<String> {
    explicit_account_id(auth).or_else(|| derived_account_id(auth))
}
fn json_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(value) => Some(i64::from(*value)),
        Value::Number(value) => value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(|value| value.trunc() as i64)
            }),
        _ => None,
    }
}
fn jwt_expiration(token: &str) -> Option<i64> {
    json_integer(jwt_claims(token).get("exp")?)
}
fn device_authorization(value: &Value) -> Option<Value> {
    ["authorization_code", "code_challenge", "code_verifier"]
        .into_iter()
        .all(|key| value[key].as_str().is_some_and(|value| !value.is_empty()))
        .then(|| value.clone())
}
fn device_user_code(device: &Value) -> Option<String> {
    let selected = if python_token_truthy(device.get("user_code")) {
        device.get("user_code")
    } else {
        device.get("usercode")
    };
    selected
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
fn device_poll_interval(value: Option<&Value>) -> Result<u64> {
    let parsed = match value {
        None | Some(Value::Null) => 5,
        Some(Value::Number(value)) => {
            if let Some(value) = value.as_u64() {
                return Ok(value.max(5));
            }
            value
                .as_i64()
                .ok_or_else(|| anyhow!("invalid literal for int() with base 10: '{value}'"))?
        }
        Some(Value::String(value)) if value.is_empty() => 5,
        Some(Value::String(value)) => value
            .trim()
            .parse::<i64>()
            .map_err(|_| anyhow!("invalid literal for int() with base 10: '{value}'"))?,
        Some(Value::Bool(false)) => 5,
        Some(Value::Bool(true)) => {
            return Err(anyhow!("invalid literal for int() with base 10: 'True'"));
        }
        Some(Value::Array(value)) if value.is_empty() => 5,
        Some(Value::Array(value)) => {
            return Err(anyhow!(
                "invalid literal for int() with base 10: '{value:?}'"
            ));
        }
        Some(Value::Object(value)) if value.is_empty() => 5,
        Some(Value::Object(_)) => {
            return Err(anyhow!(
                "invalid literal for int() with base 10: '<object>'"
            ));
        }
    };
    Ok(parsed.max(5) as u64)
}
fn build_auth_record(
    access: &str,
    refresh: &str,
    identity: &str,
    prior_account: Option<String>,
) -> Value {
    let mut record = json!({
        "access_token": access,
        "refresh_token": refresh,
        "id_token": identity,
        "expires_at": jwt_expiration(access),
    });
    let account = prior_account.or_else(|| derived_account_id(&record));
    record["account_id"] = account.map(Value::String).unwrap_or(Value::Null);
    record
}
fn expires_at(auth: &Value) -> Option<f64> {
    let value = auth.get("expires_at")?;
    match value {
        Value::Bool(value) => Some(f64::from(u8::from(*value))),
        Value::Number(value) => value
            .as_f64()
            .or_else(|| value.as_u64().map(|value| value as f64)),
        _ => None,
    }
}
fn now_seconds() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

impl Runtime {
    pub fn open(runtime_root: &Path) -> Result<Self> {
        let root = runtime_root.join("provider-auth");
        std::fs::create_dir_all(&root)?;
        let chatgpt_root = root.join("chatgpt");
        std::fs::create_dir_all(&chatgpt_root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
            std::fs::set_permissions(&chatgpt_root, std::fs::Permissions::from_mode(0o700))?;
        }
        let user_agent =
            std::env::var("LITELLM_USER_AGENT").unwrap_or_else(|_| OAUTH_USER_AGENT.to_owned());
        Ok(Self {
            root,
            client: reqwest::Client::builder()
                .user_agent(user_agent)
                .redirect(reqwest::redirect::Policy::limited(20))
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(600))
                .build()?,
            state: Arc::default(),
            refresh_locks: Arc::default(),
            refresh_failed_at: Arc::default(),
            refresh_settled: Arc::default(),
            device_url: DEVICE_URL.to_owned(),
            device_poll_url: DEVICE_TOKEN_URL.to_owned(),
            token_url: TOKEN_URL.to_owned(),
            verify_url: VERIFY_URL.to_owned(),
        })
    }

    fn read_credential(&self, reference: &str) -> Result<Option<Value>> {
        let path = secure_chatgpt_auth_file(&self.root, reference, false)?;
        read_json(&path)
    }
    fn write_credential(&self, reference: &str, value: &Value) -> Result<()> {
        let path = secure_chatgpt_auth_file(&self.root, reference, true)?;
        write_private(&path, value)
    }
    fn read_active_ref(&self) -> String {
        read_json(&self.root.join("active-openai.json"))
            .ok()
            .flatten()
            .and_then(|value| value["credential_ref"].as_str().map(str::to_owned))
            .and_then(|reference| validated_ref(&reference).ok())
            .unwrap_or_default()
    }
    fn write_active_ref(&self, reference: &str) -> Result<()> {
        let reference = validated_ref(reference)?;
        write_private(
            &self.root.join("active-openai.json"),
            &json!({
                "credential_ref": reference,
                "updated_at": chrono::Utc::now().timestamp(),
            }),
        )
    }
    fn clear_active_ref(&self, reference: Option<&str>) {
        if let Some(reference) = reference
            && self.read_active_ref() != reference.trim()
        {
            return;
        }
        match std::fs::remove_file(self.root.join("active-openai.json")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    fn active_ref(&self, known_ref: Option<&str>, known_auth: Option<&Value>) -> String {
        let active = self.read_active_ref();
        if !active.is_empty() {
            let auth = if known_ref == Some(active.as_str()) {
                known_auth.cloned()
            } else {
                self.read_credential(&active).ok().flatten()
            };
            if auth
                .as_ref()
                .and_then(|auth| auth["access_token"].as_str())
                .is_some_and(|token| !token.is_empty())
            {
                return active;
            }
            self.clear_active_ref(Some(&active));
        }
        let legacy =
            read_json(&chatgpt_auth_path(&self.root, "chatgpt-account").unwrap_or_default())
                .ok()
                .flatten();
        if legacy
            .as_ref()
            .and_then(|auth| auth["access_token"].as_str())
            .is_some_and(|token| !token.is_empty())
        {
            return "chatgpt-account".to_owned();
        }
        String::new()
    }
    fn persist_state(&self, reference: &str, state: &Value) -> Result<()> {
        let path = profile(&self.root, reference)?;
        let mut metadata = read_json(&path)?.unwrap_or_else(|| json!({}));
        if let Some(changes) = state.as_object() {
            for (key, value) in changes {
                if !matches!(
                    key.as_str(),
                    "access_token" | "refresh_token" | "id_token" | "token"
                ) {
                    metadata[key] = value.clone();
                }
            }
        }
        metadata["updated_at"] = json!(chrono::Utc::now().timestamp());
        write_private(&path, &metadata)
    }
    fn pending_authorization(&self, reference: &str) -> Option<Value> {
        let state = {
            let guard = self.state.lock().ok()?;
            let attempt = guard.attempts.get(reference)?;
            if !attempt.live || attempt.state["status"] != "authorizing" {
                return None;
            }
            attempt.state.clone()
        };
        let mut result = json!({
            "status": "authorizing",
            "configured": false,
            "active": false,
        });
        for key in ["user_code", "verification_uri"] {
            if let Some(value) = state[key].as_str().filter(|value| !value.is_empty()) {
                result[key] = json!(value);
            }
        }
        let identity = self
            .read_credential(reference)
            .ok()
            .flatten()
            .map(|auth| account_identity(&auth))
            .unwrap_or_default();
        if !identity.is_empty() {
            result["account"] = json!(identity);
        }
        Some(result)
    }
    fn refresh_lock(&self, reference: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap()
            .entry(reference.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
    fn refresh_is_backed_off(&self, reference: &str) -> bool {
        self.refresh_failed_at
            .lock()
            .ok()
            .and_then(|failed| failed.get(reference).copied())
            .is_some_and(|failed| failed.elapsed() < Duration::from_secs(60))
    }
    fn settled_refresh(&self, reference: &str) -> Option<Value> {
        let settled = self.refresh_settled.lock().ok()?.get(reference).cloned()?;
        expires_at(&settled)
            .filter(|expires| now_seconds() < *expires - 60.0)
            .map(|_| settled)
    }
    async fn exchange_refresh(&self, stored: &Value, path: &Path) -> Result<Value> {
        let refresh = match stored["refresh_token"]
            .as_str()
            .filter(|value| !value.is_empty())
        {
            Some(value) => value.to_owned(),
            None => return Err(anyhow!("provider refresh token is unavailable")),
        };
        let next: Value = self
            .client
            .post(&self.token_url)
            .json(&json!({
                "client_id": CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": refresh,
                "scope": "openid profile email"
            }))
            .timeout(Duration::from_secs(30))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let access = next["access_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("provider token refresh response was incomplete"))?;
        let identity = next["id_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("provider token refresh response was incomplete"))?;
        let rotated_refresh = next["refresh_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or(&refresh);
        let prior_account = account_id(stored);
        let record = build_auth_record(access, rotated_refresh, identity, prior_account);
        write_private(path, &record)?;
        Ok(record)
    }
    async fn refresh_now(&self, reference: &str) -> Option<Value> {
        let path = secure_chatgpt_auth_file(&self.root, reference, false).ok()?;
        let stored = read_json(&path).ok()??;
        if stored["refresh_token"]
            .as_str()
            .is_none_or(|value| value.is_empty())
        {
            return None;
        }
        if expires_at(&stored).is_some_and(|expires| now_seconds() < expires - 60.0) {
            return Some(stored);
        }
        match self.exchange_refresh(&stored, &path).await {
            Ok(record) => {
                if let Ok(mut failed) = self.refresh_failed_at.lock() {
                    failed.remove(reference);
                }
                if let Ok(mut settled) = self.refresh_settled.lock() {
                    settled.insert(reference.to_owned(), record.clone());
                }
                Some(record)
            }
            Err(_) => {
                if let Ok(mut failed) = self.refresh_failed_at.lock() {
                    failed.insert(reference.to_owned(), Instant::now());
                }
                None
            }
        }
    }
    fn spawn_background_refresh(&self, reference: &str) {
        if self.refresh_is_backed_off(reference) {
            return;
        }
        if self.settled_refresh(reference).is_some() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(path) = secure_chatgpt_auth_file(&self.root, reference, false).ok() else {
            return;
        };
        let Some(stored) = read_json(&path).ok().flatten() else {
            return;
        };
        if stored["refresh_token"]
            .as_str()
            .is_none_or(|value| value.is_empty())
        {
            return;
        }
        let lock = self.refresh_lock(reference);
        let Ok(guard) = lock.clone().try_lock_owned() else {
            return;
        };
        let runtime = self.clone();
        let reference = reference.to_owned();
        handle.spawn(async move {
            let _guard = guard;
            runtime.refresh_now(&reference).await;
        });
    }
    async fn refresh_tokens(&self, reference: &str, wait: bool) -> Option<Value> {
        if self.refresh_is_backed_off(reference) {
            return None;
        }
        if let Some(settled) = self.settled_refresh(reference) {
            return Some(settled);
        }
        if !wait {
            self.spawn_background_refresh(reference);
            return None;
        }
        let path = secure_chatgpt_auth_file(&self.root, reference, false).ok()?;
        let stored = read_json(&path).ok()??;
        if stored["refresh_token"]
            .as_str()
            .is_none_or(|value| value.is_empty())
        {
            return None;
        }
        let lock = self.refresh_lock(reference);
        if let Ok(_guard) = lock.clone().try_lock_owned() {
            return self.refresh_now(reference).await;
        }
        let _guard = lock.lock_owned().await;
        self.settled_refresh(reference)
    }
    fn local_status(&self, reference: &str, spawn_refresh: bool) -> Result<Value> {
        let reference = validated_ref(reference)?;
        let auth = self
            .read_credential(&reference)?
            .unwrap_or_else(|| json!({}));
        let configured = auth["access_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty());
        let active = self.active_ref(Some(&reference), configured.then_some(&auth)) == reference;
        if configured {
            if let Some(pending) = self.pending_authorization(&reference) {
                return Ok(pending);
            }
            let mut auth = auth;
            let mut account = account_identity(&auth);
            let mut expiry = expires_at(&auth);
            if expiry.is_some_and(|expires| now_seconds() >= expires) {
                if let Some(refreshed) = self.settled_refresh(&reference) {
                    auth = refreshed;
                    account = account_identity(&auth);
                    expiry = expires_at(&auth);
                } else if spawn_refresh {
                    self.spawn_background_refresh(&reference);
                }
            }
            let status = if expiry.is_some_and(|expires| now_seconds() >= expires) {
                "expired"
            } else {
                "signed_in"
            };
            let mut result = json!({
                "status": status,
                "configured": true,
                "active": active,
            });
            if let Some(value) = auth.get("expires_at").filter(|value| !value.is_null()) {
                result["expires_at"] = value.clone();
            }
            if !account.is_empty() {
                result["account"] = json!(account);
            }
            return Ok(result);
        }
        let state = {
            let guard = self
                .state
                .lock()
                .map_err(|_| anyhow!("provider auth state unavailable"))?;
            guard
                .attempts
                .get(&reference)
                .map(|attempt| attempt.state.clone())
                .unwrap_or(Value::Null)
        };
        let status = state["status"]
            .as_str()
            .filter(|status| {
                matches!(
                    *status,
                    "signed_out"
                        | "authorizing"
                        | "signed_in"
                        | "expired"
                        | "error"
                        | "unsupported"
                )
            })
            .unwrap_or("signed_out");
        let mut result = json!({
            "status": status,
            "configured": false,
            "active": active,
        });
        if status == "authorizing" {
            for key in ["user_code", "verification_uri"] {
                if let Some(value) = state[key].as_str().filter(|value| !value.is_empty()) {
                    result[key] = json!(value);
                }
            }
        }
        Ok(result)
    }
    async fn status(&self, reference: &str) -> Result<Value> {
        self.local_status(reference, true)
    }
    pub fn projection_status(&self, reference: &str) -> Value {
        self.local_status(reference, true)
            .unwrap_or_else(|_| json!({}))
    }

    /// Return a credential with LiteLLM's request-time expiry skew and account
    /// derivation rules. The gateway consumes this path; Core's own roster and
    /// probe operations use `core_credential` instead.
    pub async fn credential(&self, reference: &str) -> Result<(String, Option<String>)> {
        let reference = validated_ref(reference)?;
        let path = secure_chatgpt_auth_file(&self.root, &reference, false)?;
        let mut record =
            read_json(&path)?.ok_or_else(|| anyhow!("provider account is signed out"))?;
        let has_access = record["access_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty());
        let mut expiry = expires_at(&record);
        if has_access && expiry.is_none() {
            expiry = record["access_token"]
                .as_str()
                .and_then(jwt_expiration)
                .map(|value| value as f64);
            if let Some(value) = expiry {
                record["expires_at"] = json!(value as i64);
                let _ = write_private(&path, &record);
            }
        }
        let fresh = has_access && expiry.is_some_and(|expires| now_seconds() < expires - 60.0);
        if !fresh {
            let lock = self.refresh_lock(&reference);
            if let Ok(_guard) = lock.clone().try_lock_owned() {
                record = self
                    .exchange_refresh(&record, &path)
                    .await
                    .map_err(|_| anyhow!("provider account has expired"))?;
            } else {
                let _guard = lock.lock_owned().await;
                record =
                    read_json(&path)?.ok_or_else(|| anyhow!("provider account is signed out"))?;
                let refreshed_expiry = expires_at(&record);
                let access = record["access_token"]
                    .as_str()
                    .filter(|token| !token.is_empty());
                if access.is_none()
                    || !refreshed_expiry.is_some_and(|expires| now_seconds() < expires - 60.0)
                {
                    return Err(anyhow!("provider account has expired"));
                }
            }
        }
        let access = record["access_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("provider account has expired"))?
            .to_owned();
        let account = account_id(&record);
        if explicit_account_id(&record).is_none()
            && let Some(account) = account.as_ref()
        {
            record["account_id"] = json!(account);
            let _ = write_private(&path, &record);
        }
        Ok((access, account))
    }

    /// Return the credential as Core's own account roster and probes see it.
    /// Core refreshes only when a stored numeric expiry has passed, uses no
    /// expiry skew, and sends only the account id stored by the credential.
    pub async fn core_credential(&self, reference: &str) -> Result<(String, Option<String>)> {
        let reference = validated_ref(reference)?;
        let mut record = self
            .read_credential(&reference)?
            .ok_or_else(|| anyhow!("provider account is signed out"))?;
        if expires_at(&record).is_some_and(|expires| now_seconds() >= expires)
            && let Some(refreshed) = self.refresh_tokens(&reference, true).await
        {
            record = refreshed;
        }
        let access = record["access_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("provider account has expired"))?
            .to_owned();
        Ok((access, explicit_account_id(&record)))
    }

    /// Forget every credential owned by a provider after its deletion commits.
    ///
    /// The original manager calls ``logout(kind, ref)`` for each account and
    /// ignores cleanup failures.  Keep the provider-wide operation here so a
    /// deleted row cannot leave a live auth file or a stale active-slot marker
    /// behind.
    pub(crate) fn cleanup_deleted_provider(&self, kind: &str, references: &[String]) {
        for raw in references {
            let Ok(reference) = validated_ref(raw) else {
                continue;
            };
            let Ok(path) = profile(&self.root, &reference) else {
                continue;
            };
            if read_json(&path)
                .ok()
                .flatten()
                .is_some_and(|record| profile_kind_conflicts(&record, kind))
            {
                continue;
            }
            if let Ok(mut state) = self.state.lock() {
                let generation = state
                    .generations
                    .get(&reference)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
                state.generations.insert(reference.clone(), generation);
                state.attempts.remove(&reference);
            }
            let signed_out = json!({
                "status": "signed_out",
                "configured": false,
                "user_code": "",
                "verification_uri": "",
            });
            let _ = self.persist_state(&reference, &signed_out);
            if kind == "openai_login" {
                let auth_path = match secure_chatgpt_auth_file(&self.root, &reference, false) {
                    Ok(path) => path,
                    Err(_) => continue,
                };
                match std::fs::remove_file(&auth_path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => continue,
                }
                self.clear_active_ref(Some(&reference));
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => continue,
            }
            if let Ok(mut settled) = self.refresh_settled.lock() {
                settled.remove(&reference);
            }
            if let Ok(mut failed) = self.refresh_failed_at.lock() {
                failed.remove(&reference);
            }
        }
    }

    fn authorize_provider(&self, config: &Value, provider: &str, account: &str) -> Result<()> {
        ensure!(
            !provider.is_empty() && provider.len() <= 160,
            "invalid provider id"
        );
        let row = config["providers"]
            .get(provider)
            .ok_or_else(|| anyhow!("provider is unavailable"))?;
        ensure!(
            row[AUTH_META]["kind"] == "openai_login",
            "account login is unavailable for this provider"
        );
        let mut known = row["auth_accounts"].as_array().cloned().unwrap_or_default();
        let legacy = row[AUTH_META]["credential_ref"]
            .as_str()
            .unwrap_or_default();
        if known.is_empty() && !legacy.is_empty() {
            known.push(json!({"ref":legacy}));
        }
        ensure!(
            known.iter().any(|a| a["ref"] == account),
            "provider credential account is unavailable"
        );
        Ok(())
    }

    fn operation_result(method: &str, provider: &str, account: &str, status: Value) -> Value {
        let auth_status = status["status"]
            .as_str()
            .or_else(|| status["auth_status"].as_str())
            .unwrap_or("error");
        let mut result = json!({
            "operation": method,
            "provider_id": provider,
            "account_ref": account,
            "auth_kind": "openai_login",
            "auth_status": auth_status,
            "configured": status["configured"] == true,
        });
        for key in [
            "verification_uri",
            "user_code",
            "redirect_uri",
            "active",
            "expires_at",
            "account",
        ] {
            if let Some(value) = status.get(key).filter(|value| !value.is_null()) {
                result[key] = value.clone();
            }
        }
        result
    }

    fn is_current(&self, account: &str, generation: u64) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.generations.get(account) == Some(&generation))
    }

    async fn run_device_login(&self, account: String, generation: u64) {
        let result = self.device_login(&account, generation).await;
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        if state.generations.get(&account) != Some(&generation) {
            return;
        }
        match result {
            Ok(record) => {
                // The credential and the account marker are separate writes.
                // Claim the slot only while this attempt is still current.
                let written = self.write_credential(&account, &record);
                self.claim_device_slot(&mut state, &account, generation, &record, written);
            }
            Err(error) => {
                let attempt = Attempt {
                    state: json!({
                        "kind": "openai_login",
                        "status": "error",
                        "configured": false,
                        "last_error": safe_error(&error.to_string()),
                        "user_code": "",
                        "verification_uri": "",
                    }),
                    live: false,
                };
                self.store_attempt(&mut state, &account, generation, attempt);
            }
        }
    }

    fn claim_device_slot(
        &self,
        state: &mut State,
        account: &str,
        generation: u64,
        record: &Value,
        written: Result<()>,
    ) -> bool {
        if state.generations.get(account) != Some(&generation) {
            return false;
        }
        let saved: Result<()> = written.and_then(|_| {
            if self.active_ref(None, None).is_empty() {
                self.write_active_ref(account)?;
            }
            Ok(())
        });
        let attempt = match saved {
            Ok(()) => Attempt {
                state: json!({
                    "kind": "openai_login",
                    "status": "signed_in",
                    "configured": true,
                    "expires_at": record.get("expires_at").cloned().unwrap_or(Value::Null),
                    "user_code": "",
                    "verification_uri": "",
                }),
                live: false,
            },
            Err(error) => Attempt {
                state: json!({
                    "kind": "openai_login",
                    "status": "error",
                    "configured": false,
                    "last_error": safe_error(&error.to_string()),
                    "user_code": "",
                    "verification_uri": "",
                }),
                live: false,
            },
        };
        let metadata = attempt.state.clone();
        state.attempts.insert(account.to_owned(), attempt);
        let _ = self.persist_state(account, &metadata);
        true
    }

    fn store_attempt(
        &self,
        state: &mut State,
        account: &str,
        generation: u64,
        attempt: Attempt,
    ) -> bool {
        if state.generations.get(account) != Some(&generation) {
            return false;
        }
        let metadata = attempt.state.clone();
        state.attempts.insert(account.to_owned(), attempt);
        let _ = self.persist_state(account, &metadata);
        true
    }

    async fn device_login(&self, account: &str, generation: u64) -> Result<Value> {
        if !self.is_current(account, generation) {
            return Err(anyhow!("login cancelled"));
        }
        secure_chatgpt_auth_file(&self.root, account, true)?;
        let response = self
            .client
            .post(&self.device_url)
            .json(&json!({"client_id": CLIENT_ID}))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| anyhow!("Failed to request device code: {error}"))?;
        let device: Value = response
            .json()
            .await
            .map_err(|error| anyhow!("Failed to request device code: {error}"))?;
        let id = device["device_auth_id"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("Device code response missing fields: {device}"))?
            .to_owned();
        let code = device_user_code(&device)
            .ok_or_else(|| anyhow!("Device code response missing fields: {device}"))?;
        let interval = device_poll_interval(device.get("interval"))?;
        if !self.is_current(account, generation) {
            return Err(anyhow!("login cancelled"));
        }
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| anyhow!("provider auth state unavailable"))?;
            if state.generations.get(account) != Some(&generation) {
                return Err(anyhow!("login cancelled"));
            }
            let challenge = json!({
                "kind": "openai_login",
                "status": "authorizing",
                "configured": false,
                "verification_uri": &self.verify_url,
                "user_code": &code,
            });
            state.attempts.insert(
                account.to_owned(),
                Attempt {
                    state: challenge.clone(),
                    live: true,
                },
            );
            self.persist_state(account, &challenge)?;
            drop(state);
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(900);
        let authorization = loop {
            if tokio::time::Instant::now() >= end {
                return Err(anyhow!("Timed out waiting for device authorization"));
            }
            let response = self
                .client
                .post(&self.device_poll_url)
                .json(&json!({"device_auth_id":&id,"user_code":&code}))
                .send()
                .await
                .map_err(|error| anyhow!("Polling failed: {error}"))?;
            let status = response.status();
            if status == reqwest::StatusCode::OK {
                let value: Value = response
                    .json()
                    .await
                    .map_err(|error| anyhow!("Polling failed: {error}"))?;
                if !value.is_object() {
                    return Err(anyhow!("Polling failed: response is not a JSON object"));
                }
                if let Some(authorization) = device_authorization(&value) {
                    break authorization;
                }
            } else if !matches!(
                status,
                reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::NOT_FOUND
            ) {
                response
                    .error_for_status()
                    .map_err(|error| anyhow!("Polling failed: {error}"))?;
            }
            tokio::time::sleep(Duration::from_secs(interval)).await;
        };
        if !self.is_current(account, generation) {
            return Err(anyhow!("login cancelled"));
        }
        let redirect = format!("{AUTH}/deviceauth/callback");
        let authorization_code = authorization["authorization_code"]
            .as_str()
            .unwrap_or_default();
        let code_verifier = authorization["code_verifier"].as_str().unwrap_or_default();
        let form = format!(
            "grant_type=authorization_code&code={authorization_code}&redirect_uri={redirect}&client_id={CLIENT_ID}&code_verifier={code_verifier}"
        );
        let token_response = self
            .client
            .post(&self.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form)
            .send()
            .await
            .map_err(|error| anyhow!("Token exchange failed: {error}"))?;
        let tokens: Value = token_response
            .error_for_status()
            .map_err(|error| anyhow!("Token exchange failed: {error}"))?
            .json()
            .await
            .map_err(|error| anyhow!("Token exchange failed: {error}"))?;
        let access = tokens["access_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("Token exchange response missing fields: {tokens}"))?;
        let refresh = tokens["refresh_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("Token exchange response missing fields: {tokens}"))?;
        let identity = tokens["id_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("Token exchange response missing fields: {tokens}"))?;
        Ok(build_auth_record(access, refresh, identity, None))
    }

    pub async fn operation(&self, config: &Value, method: &str, params: &Value) -> Result<Value> {
        let provider = params["provider_id"].as_str().unwrap_or_default();
        let mut account = selected_account_ref(params).unwrap_or_default().to_owned();
        if account.is_empty() {
            account = config["providers"][provider]["auth_accounts"]
                .as_array()
                .and_then(|accounts| accounts.first())
                .and_then(|account| account["ref"].as_str())
                .or_else(|| config["providers"][provider][AUTH_META]["credential_ref"].as_str())
                .unwrap_or_default()
                .trim()
                .to_owned();
        }
        if method == "provider_auth_activate"
            && let Some(configured) = config["providers"][provider][AUTH_META]["credential_ref"]
                .as_str()
                .map(str::trim)
                .filter(|reference| !reference.is_empty())
        {
            account = configured.to_owned();
        }
        self.authorize_provider(config, provider, &account)?;
        let account = validated_ref(&account)?;
        match method {
            "provider_auth_status" => {
                let status = self.status(&account).await?;
                Ok(Self::operation_result(method, provider, &account, status))
            }
            "provider_auth_start" => {
                let generation = {
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|_| anyhow!("provider auth state unavailable"))?;
                    let generation = state.generations.get(&account).copied().unwrap_or(0) + 1;
                    state.generations.insert(account.clone(), generation);
                    let changes = json!({
                        "kind": "openai_login",
                        "status": "authorizing",
                        "configured": false,
                        "last_error": "",
                    });
                    if let Ok(mut failed) = self.refresh_failed_at.lock() {
                        failed.remove(&account);
                    }
                    if let Ok(mut settled) = self.refresh_settled.lock() {
                        settled.remove(&account);
                    }
                    self.persist_state(&account, &changes)?;
                    let mut initial = read_json(&profile(&self.root, &account)?)?
                        .unwrap_or_else(|| changes.clone());
                    if let Some(row) = initial.as_object_mut() {
                        for key in ["token", "access_token", "refresh_token", "id_token"] {
                            row.remove(key);
                        }
                    }
                    state.attempts.insert(
                        account.clone(),
                        Attempt {
                            state: initial,
                            live: true,
                        },
                    );
                    generation
                };
                let initial_status = self.local_status(&account, false)?;
                let runtime = self.clone();
                let task_account = account.clone();
                tokio::spawn(async move {
                    runtime.run_device_login(task_account, generation).await;
                });
                Ok(Self::operation_result(
                    method,
                    provider,
                    &account,
                    initial_status,
                ))
            }
            "provider_auth_cancel" => {
                let signed_out = json!({
                    "status": "signed_out",
                    "configured": false,
                    "user_code": "",
                    "verification_uri": "",
                });
                {
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|_| anyhow!("provider auth state unavailable"))?;
                    let generation = state.generations.get(&account).copied().unwrap_or(0) + 1;
                    state.generations.insert(account.clone(), generation);
                    if self.persist_state(&account, &signed_out).is_ok() {
                        state.attempts.insert(
                            account.clone(),
                            Attempt {
                                state: signed_out.clone(),
                                live: false,
                            },
                        );
                    }
                }
                Ok(Self::operation_result(
                    method, provider, &account, signed_out,
                ))
            }
            "provider_auth_logout" => {
                if let Some(metadata) = read_json(&profile(&self.root, &account)?)?
                    && profile_kind_conflicts(&metadata, "openai_login")
                {
                    return Err(anyhow!(
                        "Provider credential profile belongs to another login method"
                    ));
                }
                let signed_out = json!({
                    "status": "signed_out",
                    "configured": false,
                    "user_code": "",
                    "verification_uri": "",
                });
                {
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|_| anyhow!("provider auth state unavailable"))?;
                    let generation = state.generations.get(&account).copied().unwrap_or(0) + 1;
                    state.generations.insert(account.clone(), generation);
                    if self.persist_state(&account, &signed_out).is_ok() {
                        state.attempts.insert(
                            account.clone(),
                            Attempt {
                                state: signed_out.clone(),
                                live: false,
                            },
                        );
                    }
                }
                let auth_path = secure_chatgpt_auth_file(&self.root, &account, false)?;
                match std::fs::remove_file(&auth_path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        return Err(anyhow!("ChatGPT credentials could not be removed"));
                    }
                }
                match std::fs::remove_file(profile(&self.root, &account)?) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(anyhow!("Provider credentials could not be removed")),
                }
                if let Ok(mut state) = self.state.lock() {
                    state.attempts.remove(&account);
                }
                self.clear_active_ref(Some(&account));
                if let Ok(mut settled) = self.refresh_settled.lock() {
                    settled.remove(&account);
                }
                if let Ok(mut failed) = self.refresh_failed_at.lock() {
                    failed.remove(&account);
                }
                Ok(Self::operation_result(
                    method, provider, &account, signed_out,
                ))
            }
            "provider_auth_activate" => {
                let status = self.status(&account).await?;
                ensure!(
                    status["status"] == "signed_in",
                    "The OpenAI account is not signed in"
                );
                self.write_active_ref(&account)?;
                Ok(Self::operation_result(
                    method,
                    provider,
                    &account,
                    json!({"status":"signed_in","configured":true,"active":true}),
                ))
            }
            _ => Err(anyhow!("unsupported provider auth operation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        json!({"providers":{"codex":{"x-young-router-provider-auth":{"kind":"openai_login","credential_ref":"acct-1"},"auth_accounts":[{"ref":"acct-1","enabled":true}]}}})
    }

    async fn token_fixture(
        status: axum::http::StatusCode,
        response: Value,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use axum::response::IntoResponse;
        use axum::{Json, Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let route_bodies = bodies.clone();
        let app = Router::new().route(
            "/oauth/token",
            post(move |body: String| {
                let bodies = route_bodies.clone();
                let response = response.clone();
                async move {
                    bodies.lock().unwrap().push(body);
                    (status, Json(response)).into_response()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}/oauth/token"), bodies, server)
    }

    #[tokio::test]
    async fn status_is_redacted_and_logout_removes_only_owned_profile() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(dir.path()).unwrap();
        let path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        runtime
            .write_credential(
                "acct-1",
                &json!({"access_token":"access-secret","refresh_token":"refresh-secret","expires_at":chrono::Utc::now().timestamp()+3600}),
            )
            .unwrap();
        runtime.write_active_ref("acct-1").unwrap();
        let status = runtime
            .operation(
                &fixture(),
                "provider_auth_status",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        assert_eq!(status["auth_status"], "signed_in");
        assert_eq!(status["active"], true);
        assert!(status.get("access_token").is_none());
        let logout = runtime
            .operation(
                &fixture(),
                "provider_auth_logout",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        assert_eq!(logout["auth_status"], "signed_out");
        assert!(!path.exists());
        assert!(!runtime.root.join("active-openai.json").exists());
    }

    #[tokio::test]
    async fn failed_logout_retires_profile_metadata_before_reporting_the_error() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        write_private(
            &profile(&runtime.root, "acct-1").unwrap(),
            &json!({"kind":"openai_login","status":"signed_in","configured":true}),
        )
        .unwrap();
        let invalid_auth = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        std::fs::create_dir_all(&invalid_auth).unwrap();
        let error = runtime
            .operation(
                &fixture(),
                "provider_auth_logout",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "ChatGPT auth file is invalid");
        let metadata = read_json(&profile(&runtime.root, "acct-1").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(metadata["kind"], "openai_login");
        assert_eq!(metadata["status"], "signed_out");
        assert_eq!(metadata["configured"], false);
        assert_eq!(metadata["user_code"], "");
        assert_eq!(metadata["verification_uri"], "");
    }

    #[tokio::test]
    async fn fresh_credential_derives_and_persists_litellm_account_id_privately() {
        use base64::Engine;
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(dir.path()).unwrap();
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"exp":chrono::Utc::now().timestamp()+3600}).to_string());
        let identity = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({"https://api.openai.com/auth":{"chatgpt_account_id":"acct-private"}})
                .to_string(),
        );
        runtime
            .write_credential(
                "acct-1",
                &json!({"access_token":format!("header.{payload}.sig"),"refresh_token":"refresh-secret","id_token":format!("header.{identity}.sig"),"expires_at":chrono::Utc::now().timestamp()+3600}),
            )
            .unwrap();
        let (access, account) = runtime.credential("acct-1").await.unwrap();
        assert!(access.contains("header."));
        assert_eq!(account.as_deref(), Some("acct-private"));
        let stored: Value = serde_json::from_slice(
            &std::fs::read(chatgpt_auth_path(&runtime.root, "acct-1").unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["account_id"], "acct-private");
    }

    #[tokio::test]
    async fn gateway_credential_derives_a_missing_expiry_from_its_access_token() {
        use base64::Engine;
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let expiration = chrono::Utc::now().timestamp() + 3600;
        let access = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(json!({"exp":expiration}).to_string())
        );
        let path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        runtime
            .write_credential(
                "acct-1",
                &json!({"access_token":access,"refresh_token":"refresh-secret"}),
            )
            .unwrap();
        let (returned, _) = runtime.credential("acct-1").await.unwrap();
        assert_eq!(returned, access);
        let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(stored["expires_at"], expiration);
    }

    #[tokio::test]
    async fn gateway_credential_refreshes_inside_expiry_skew_and_rotates_profile() {
        use axum::{Json, Router, routing::post};
        use base64::Engine;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let next_access = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(json!({"exp":chrono::Utc::now().timestamp()+3600}).to_string())
        );
        let next_id = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":"rotated-account"}})
                    .to_string()
            )
        );
        let response =
            json!({"access_token":next_access,"refresh_token":"refresh-2","id_token":next_id});
        let upstream = Router::new().route(
            "/oauth/token",
            post(move || {
                let response = response.clone();
                async move { Json(response) }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(dir.path()).unwrap();
        runtime.token_url = format!("http://{address}/oauth/token");
        let path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        runtime
            .write_credential(
                "acct-1",
                &json!({"access_token":"expired-access","refresh_token":"refresh-1","id_token":"old-id","expires_at":chrono::Utc::now().timestamp()+30}),
            )
            .unwrap();
        let (access, account) = runtime.credential("acct-1").await.unwrap();
        assert!(access.contains(&next_access));
        assert_eq!(account.as_deref(), Some("rotated-account"));
        let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "refresh-2");
        assert_eq!(stored["access_token"], next_access);
        task.abort();
    }

    #[tokio::test]
    async fn core_credential_keeps_core_expiry_and_stored_account_rules() {
        use base64::Engine;
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let expiration = chrono::Utc::now().timestamp() + 3600;
        let access = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(json!({"exp":expiration}).to_string())
        );
        let identity = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":"derived-only"}})
                    .to_string()
            )
        );
        let path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        runtime
            .write_credential(
                "acct-1",
                &json!({
                    "access_token":access,
                    "refresh_token":"refresh-secret",
                    "id_token":identity,
                    "expires_at":chrono::Utc::now().timestamp()+30
                }),
            )
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let (token, account) = runtime.core_credential("acct-1").await.unwrap();
        assert_eq!(token, access);
        assert_eq!(account, None);
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[tokio::test]
    async fn refresh_keeps_prior_account_id_and_drops_non_litellm_fields() {
        use base64::Engine;
        let access = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(json!({"exp":chrono::Utc::now().timestamp()+3600}).to_string())
        );
        let identity = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":"new-derived"}})
                    .to_string()
            )
        );
        let (url, _, server) = token_fixture(
            axum::http::StatusCode::OK,
            json!({"access_token":access,"refresh_token":"refresh-2","id_token":identity}),
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.token_url = url;
        let path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        runtime
            .write_credential(
                "acct-1",
                &json!({
                    "access_token":"old-access",
                    "refresh_token":"refresh-1",
                    "id_token":"old-id",
                    "expires_at":1,
                    "account_id":"cached-account",
                    "unknown_field":"discard-me",
                    "device_code_requested_at":123
                }),
            )
            .unwrap();
        let (_, account) = runtime.credential("acct-1").await.unwrap();
        assert_eq!(account.as_deref(), Some("cached-account"));
        let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mut keys = stored
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "access_token",
                "account_id",
                "expires_at",
                "id_token",
                "refresh_token"
            ]
        );
        assert_eq!(stored["account_id"], "cached-account");
        server.abort();
    }

    #[tokio::test]
    async fn refresh_prefers_old_token_account_id_over_newly_rotated_tokens() {
        use base64::Engine;
        let old_id = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":"old-token-account"}})
                    .to_string()
            )
        );
        let new_access = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(json!({"exp":chrono::Utc::now().timestamp()+3600}).to_string())
        );
        let new_id = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":"new-token-account"}})
                    .to_string()
            )
        );
        let (url, _, server) = token_fixture(
            axum::http::StatusCode::OK,
            json!({"access_token":new_access,"refresh_token":"refresh-2","id_token":new_id}),
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.token_url = url;
        let path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        runtime
            .write_credential(
                "acct-1",
                &json!({
                    "access_token":"old-access",
                    "refresh_token":"refresh-1",
                    "id_token":old_id,
                    "expires_at":1,
                    "unknown_field":"discard-me"
                }),
            )
            .unwrap();
        let (_, account) = runtime.credential("acct-1").await.unwrap();
        assert_eq!(account.as_deref(), Some("old-token-account"));
        let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(stored["account_id"], "old-token-account");
        assert!(stored.get("unknown_field").is_none());
        server.abort();
    }

    #[tokio::test]
    async fn gateway_refresh_refusal_never_returns_the_stale_access_token() {
        let (url, _, server) = token_fixture(
            axum::http::StatusCode::BAD_REQUEST,
            json!({"error":"invalid_grant"}),
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.token_url = url;
        runtime
            .write_credential(
                "acct-1",
                &json!({"access_token":"stale-access","refresh_token":"refused","expires_at":1}),
            )
            .unwrap();
        assert!(runtime.credential("acct-1").await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn status_while_authorizing_does_not_hide_old_account_as_signed_in() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(dir.path()).unwrap();
        runtime
            .write_credential(
                "acct-1",
                &json!({"access_token":"header.payload.sig","refresh_token":"refresh","expires_at":chrono::Utc::now().timestamp()+3600}),
            )
            .unwrap();
        runtime.state.lock().unwrap().attempts.insert(
            "acct-1".into(),
            Attempt {
                state: json!({"status":"authorizing","verification_uri":VERIFY_URL,"user_code":"ABCD-1234"}),
                live: true,
            },
        );
        let result = runtime
            .operation(
                &fixture(),
                "provider_auth_status",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        assert_eq!(result["auth_status"], "authorizing");
        assert_eq!(result["user_code"], "ABCD-1234");
    }

    #[test]
    fn credential_references_cannot_escape_profile_directory() {
        for value in ["../escape", "a/b", "", ".hidden"] {
            assert!(profile(Path::new("/tmp/auth"), value).is_err(), "{value}");
        }
        assert_eq!(validated_ref("  acct-1  ").unwrap(), "acct-1");
    }

    #[test]
    fn account_reference_uses_the_first_present_field() {
        assert_eq!(
            selected_account_ref(&json!({"account_ref":" acct-1 "})),
            Some("acct-1")
        );
        assert_eq!(
            selected_account_ref(&json!({"credential_ref":"acct-2"})),
            Some("acct-2")
        );
        assert_eq!(
            selected_account_ref(&json!({"account_ref":"","credential_ref":"acct-2"})),
            None
        );
        assert_eq!(
            selected_account_ref(&json!({"account_ref":null,"credential_ref":"acct-2"})),
            None
        );
    }

    #[test]
    fn account_email_and_litellm_account_id_use_their_original_jwt_rules() {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({
                "email": "person@example.com",
                "https://api.openai.com/auth": {"chatgpt_account_id": "acct-private"},
            })
            .to_string(),
        );
        let two_segment = format!("header.{payload}");
        let two_segment_auth = json!({"id_token": two_segment, "access_token": two_segment});
        assert!(jwt_claims(&two_segment).is_object());
        assert_eq!(account_identity(&two_segment_auth), "");
        assert_eq!(
            account_id(&two_segment_auth).as_deref(),
            Some("acct-private")
        );

        let valid = format!("header.{payload}.signature");
        let valid_auth = json!({"id_token": valid, "access_token": valid});
        assert_eq!(jwt_claims(&valid)["email"], "person@example.com");
        assert_eq!(account_identity(&valid_auth), "person@example.com");
        assert_eq!(account_id(&valid_auth).as_deref(), Some("acct-private"));

        let identity_only = json!({
            "id_token": format!("header.{}.signature", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json!({"sub":"identity-only"}).to_string())),
            "access_token": valid,
        });
        assert_eq!(
            account_id(&identity_only),
            None,
            "LiteLLM selects a present id_token and does not fall back to access_token"
        );
    }

    #[test]
    fn device_authorization_requires_all_three_nonempty_values() {
        let complete = json!({
            "authorization_code":"code",
            "code_challenge":"challenge",
            "code_verifier":"verifier"
        });
        assert_eq!(device_authorization(&complete), Some(complete.clone()));
        for key in ["authorization_code", "code_challenge", "code_verifier"] {
            let mut incomplete = complete.clone();
            incomplete[key] = json!("");
            assert_eq!(device_authorization(&incomplete), None, "{key}");
        }
    }

    #[test]
    fn device_user_code_uses_python_truthiness_before_the_legacy_alias() {
        for falsy in [
            Value::Bool(false),
            json!(0),
            Value::Null,
            json!(""),
            json!([]),
            json!({}),
        ] {
            let device = json!({"user_code": falsy, "usercode": "ABCD"});
            assert_eq!(device_user_code(&device).as_deref(), Some("ABCD"));
        }
        assert_eq!(
            device_user_code(&json!({"user_code":"PRIMARY","usercode":"LEGACY"})).as_deref(),
            Some("PRIMARY")
        );
        assert_eq!(
            device_user_code(&json!({"user_code":true,"usercode":"LEGACY"})),
            None,
            "a truthy non-string user_code does not fall back"
        );
        assert_eq!(
            device_user_code(&json!({"user_code":"","usercode":123})),
            None
        );
    }

    #[test]
    fn device_poll_interval_matches_python_int_and_five_second_floor() {
        assert_eq!(device_poll_interval(None).unwrap(), 5);
        assert_eq!(device_poll_interval(Some(&Value::Null)).unwrap(), 5);
        assert_eq!(device_poll_interval(Some(&json!(0))).unwrap(), 5);
        assert_eq!(device_poll_interval(Some(&json!(-2))).unwrap(), 5);
        assert_eq!(device_poll_interval(Some(&json!(""))).unwrap(), 5);
        assert_eq!(device_poll_interval(Some(&json!(" 7 "))).unwrap(), 7);
        assert!(device_poll_interval(Some(&json!(5.5))).is_err());
        assert!(device_poll_interval(Some(&json!(true))).is_err());
        assert!(device_poll_interval(Some(&json!("invalid"))).is_err());
    }

    #[test]
    fn superseded_credential_write_does_not_claim_the_active_slot() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let reference = "openai-profile-superseded";
        let mut state = runtime.state.lock().unwrap();
        state.generations.insert(reference.into(), 1);
        let record = json!({
            "access_token": "synthetic-access-token",
            "refresh_token": "synthetic-refresh-token",
            "expires_at": 4102444800_u64,
        });
        let written = runtime.write_credential(reference, &record);
        state.generations.insert(reference.into(), 2);

        assert!(!runtime.claim_device_slot(&mut state, reference, 1, &record, written));
        drop(state);

        assert!(!runtime.root.join("active-openai.json").exists());
        assert_eq!(runtime.active_ref(None, None), "");
    }

    #[test]
    fn oauth_token_routes_are_confined_to_chatgpt_codex_origin() {
        assert!(trusted_endpoint("https://chatgpt.com/backend-api/codex"));
        assert!(!trusted_endpoint("http://chatgpt.com/backend-api/codex"));
        assert!(!trusted_endpoint("https://example.test/backend-api/codex"));
        assert!(!trusted_endpoint(
            "https://chatgpt.com.evil.test/backend-api/codex"
        ));
        assert!(!trusted_endpoint(
            "https://chatgpt.com/backend-api/codex?to=evil"
        ));
        assert!(!trusted_endpoint(
            "https://user@chatgpt.com/backend-api/codex"
        ));
    }

    #[tokio::test]
    async fn device_login_challenge_is_returned_and_cancel_retires_pending_poll() {
        use axum::http::{StatusCode, header};
        use axum::{Json, Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/device",
                post(|| async {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(header::LOCATION, "/challenge")],
                    )
                }),
            )
            .route(
                "/challenge",
                post(|| async {
                    Json(json!({"device_auth_id":"device-1","user_code":"ABCD-EFGH","interval":1}))
                }),
            )
            .route(
                "/poll",
                post(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({"error":"authorization_pending"})),
                    )
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.device_url = format!("http://{address}/device");
        runtime.device_poll_url = format!("http://{address}/poll");
        runtime.verify_url = "http://127.0.0.1/device".into();
        let config = fixture();
        let started = runtime
            .operation(
                &config,
                "provider_auth_start",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        assert_eq!(started["auth_status"], "authorizing");
        assert!(started.get("verification_uri").is_none());
        assert!(started.get("user_code").is_none());
        let status = loop {
            let status = runtime
                .operation(
                    &config,
                    "provider_auth_status",
                    &json!({"provider_id":"codex","account_ref":"acct-1"}),
                )
                .await
                .unwrap();
            if status["user_code"] == "ABCD-EFGH" || status["auth_status"] == "error" {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(status["auth_status"], "authorizing", "{status}");
        assert_eq!(status["verification_uri"], "http://127.0.0.1/device");
        assert_eq!(status["user_code"], "ABCD-EFGH");
        let cancelled = runtime
            .operation(
                &config,
                "provider_auth_cancel",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        assert_eq!(cancelled["auth_status"], "signed_out");
        let status = runtime
            .operation(
                &config,
                "provider_auth_status",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        assert_eq!(status["auth_status"], "signed_out");
        let auth_path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        assert_eq!(std::fs::read_to_string(auth_path).unwrap().trim(), "{}");
        let metadata = read_json(&profile(&runtime.root, "acct-1").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(metadata["kind"], "openai_login");
        assert_eq!(metadata["status"], "signed_out");
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_device_worker_finishes_its_uninterruptible_poll_like_litellm() {
        use axum::http::StatusCode;
        use axum::{Json, Router, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let first_poll = Arc::new(tokio::sync::Notify::new());
        let release_poll = Arc::new(tokio::sync::Notify::new());
        let poll_state = (calls.clone(), first_poll.clone(), release_poll.clone());
        let app = Router::new()
            .route(
                "/device",
                post(|| async {
                    Json(json!({"device_auth_id":"device-1","user_code":"ABCD-EFGH","interval":1}))
                }),
            )
            .route(
                "/poll",
                post(move || {
                    let (calls, first_poll, release_poll) = poll_state.clone();
                    async move {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            first_poll.notify_one();
                            release_poll.notified().await;
                        }
                        (
                            StatusCode::FORBIDDEN,
                            Json(json!({"error":"authorization_pending"})),
                        )
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.device_url = format!("http://{address}/device");
        runtime.device_poll_url = format!("http://{address}/poll");
        let config = fixture();
        runtime
            .operation(
                &config,
                "provider_auth_start",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), first_poll.notified())
            .await
            .unwrap();
        runtime
            .operation(
                &config,
                "provider_auth_cancel",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        release_poll.notify_one();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
        while calls.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "cancelled worker did not finish its LiteLLM poll cycle"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            runtime.status("acct-1").await.unwrap()["status"],
            "signed_out"
        );
        let auth_path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        assert_eq!(std::fs::read_to_string(auth_path).unwrap().trim(), "{}");
        server.abort();
    }

    #[tokio::test]
    async fn device_login_exchange_matches_litellm_record_and_form() {
        use axum::http::HeaderMap;
        use axum::{Json, Router, routing::post};
        use base64::Engine;
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let access = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(json!({"exp":chrono::Utc::now().timestamp()+3600}).to_string())
        );
        let identity = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":"device-account"}})
                    .to_string()
            )
        );
        let forms = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let route_forms = forms.clone();
        let tokens = json!({
            "access_token":access,
            "refresh_token":"refresh-1",
            "id_token":identity
        });
        let app = Router::new()
            .route(
                "/device",
                post(|| async {
                    Json(
                        json!({"device_auth_id":"device-1","user_code":"ABCD-EFGH","interval":"1"}),
                    )
                }),
            )
            .route(
                "/poll",
                post(|| async {
                    Json(json!({
                        "authorization_code":"authorization&1",
                        "code_challenge":"challenge-1",
                        "code_verifier":"verifier-1"
                    }))
                }),
            )
            .route(
                "/oauth/token",
                post(move |headers: HeaderMap, body: String| {
                    let forms = route_forms.clone();
                    let tokens = tokens.clone();
                    async move {
                        let content_type = headers
                            .get("content-type")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        forms.lock().unwrap().push((content_type, body));
                        Json(tokens)
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.device_url = format!("http://{address}/device");
        runtime.device_poll_url = format!("http://{address}/poll");
        runtime.token_url = format!("http://{address}/oauth/token");
        runtime.verify_url = "http://127.0.0.1/device".into();
        runtime
            .operation(
                &fixture(),
                "provider_auth_start",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        let status = loop {
            let status = runtime.status("acct-1").await.unwrap();
            if status["status"] != "authorizing" {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(status["status"], "signed_in", "{status}");

        let path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(stored["access_token"], access);
        assert_eq!(stored["refresh_token"], "refresh-1");
        assert_eq!(stored["account_id"], "device-account");
        assert!(stored["expires_at"].is_i64());
        let mut keys = stored
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "access_token",
                "account_id",
                "expires_at",
                "id_token",
                "refresh_token"
            ]
        );
        let metadata = read_json(&profile(&runtime.root, "acct-1").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(metadata["kind"], "openai_login");
        assert_eq!(metadata["status"], "signed_in");
        assert_eq!(runtime.active_ref(None, None), "acct-1");

        let forms = forms.lock().unwrap();
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0].0, "application/x-www-form-urlencoded");
        let form = &forms[0].1;
        assert!(form.contains("grant_type=authorization_code"), "{form}");
        assert!(
            form.contains(
                "code=authorization&1&redirect_uri=https://auth.openai.com/deviceauth/callback"
            ),
            "{form}"
        );
        assert!(
            form.starts_with("grant_type=authorization_code&code=authorization&1&"),
            "{form}"
        );
        assert!(
            form.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"),
            "{form}"
        );
        assert!(form.contains("code_verifier=verifier-1"), "{form}");
        server.abort();
    }

    #[tokio::test]
    async fn incomplete_device_response_persists_litellm_style_error_and_empty_auth() {
        use axum::{Json, Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/device", post(|| async { Json(json!({"interval":5})) }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.device_url = format!("http://{address}/device");
        runtime
            .operation(
                &fixture(),
                "provider_auth_start",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let metadata = loop {
            let metadata = read_json(&profile(&runtime.root, "acct-1").unwrap())
                .unwrap()
                .unwrap();
            if metadata["status"] == "error" {
                break metadata;
            }
            assert!(Instant::now() < deadline, "device error was not persisted");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(metadata["kind"], "openai_login");
        assert!(
            metadata["last_error"]
                .as_str()
                .unwrap()
                .starts_with("Device code response missing fields:"),
            "{metadata}"
        );
        let auth_path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        assert_eq!(std::fs::read_to_string(auth_path).unwrap().trim(), "{}");
        server.abort();
    }

    #[tokio::test]
    async fn non_object_device_poll_fails_before_waiting_for_another_poll() {
        use axum::{Json, Router, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let route_polls = polls.clone();
        let app = Router::new()
            .route(
                "/device",
                post(|| async {
                    Json(json!({"device_auth_id":"device-1","user_code":"ABCD","interval":5}))
                }),
            )
            .route(
                "/poll",
                post(move || {
                    let polls = route_polls.clone();
                    async move {
                        polls.fetch_add(1, Ordering::SeqCst);
                        Json(json!([]))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.device_url = format!("http://{address}/device");
        runtime.device_poll_url = format!("http://{address}/poll");
        runtime.verify_url = "http://127.0.0.1/device".into();
        runtime
            .operation(
                &fixture(),
                "provider_auth_start",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let metadata = loop {
            let metadata = read_json(&profile(&runtime.root, "acct-1").unwrap())
                .unwrap()
                .unwrap();
            if metadata["status"] == "error" {
                break metadata;
            }
            assert!(
                Instant::now() < deadline,
                "non-object poll response was not rejected immediately"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        let last_error = metadata["last_error"].as_str().unwrap();
        assert!(last_error.starts_with("Polling failed:"), "{metadata}");
        assert!(last_error.contains("JSON object"), "{metadata}");
        let auth_path = chatgpt_auth_path(&runtime.root, "acct-1").unwrap();
        assert_eq!(std::fs::read_to_string(auth_path).unwrap().trim(), "{}");
        server.abort();
    }

    #[tokio::test]
    async fn chatgpt_accounts_use_independent_original_layouts_and_activation() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let first = secure_chatgpt_auth_file(&runtime.root, "openai-profile-one", true).unwrap();
        let second = secure_chatgpt_auth_file(&runtime.root, "openai-profile-two", true).unwrap();
        assert_eq!(
            first,
            runtime.root.join("chatgpt/openai-profile-one/auth.json")
        );
        assert_ne!(first, second);
        let expiry = chrono::Utc::now().timestamp() + 3600;
        write_private(
            &first,
            &json!({"access_token":"synthetic-access-token-one","expires_at":expiry}),
        )
        .unwrap();
        write_private(
            &second,
            &json!({"access_token":"synthetic-access-token-two","expires_at":expiry}),
        )
        .unwrap();
        assert_eq!(
            runtime.status("openai-profile-one").await.unwrap()["status"],
            "signed_in"
        );
        assert_eq!(
            runtime.status("openai-profile-two").await.unwrap()["status"],
            "signed_in"
        );
        assert_eq!(runtime.active_ref(None, None), "");
        let config = json!({"providers":{"codex":{
            "x-young-router-provider-auth":{"kind":"openai_login","credential_ref":"openai-profile-one"},
            "auth_accounts":[
                {"ref":"openai-profile-one","enabled":true},
                {"ref":"openai-profile-two","enabled":true}
            ]
        }}});
        runtime
            .operation(
                &config,
                "provider_auth_activate",
                &json!({"provider_id":"codex","account_ref":"openai-profile-one"}),
            )
            .await
            .unwrap();
        assert_eq!(runtime.active_ref(None, None), "openai-profile-one");
        assert_eq!(
            runtime.status("openai-profile-one").await.unwrap()["active"],
            true
        );
        assert_eq!(
            runtime.status("openai-profile-two").await.unwrap()["active"],
            false
        );
        runtime
            .operation(
                &json!({"providers":{"codex":{
                    "x-young-router-provider-auth":{"kind":"openai_login","credential_ref":"openai-profile-two"},
                    "auth_accounts":[
                        {"ref":"openai-profile-one","enabled":true},
                        {"ref":"openai-profile-two","enabled":true}
                    ]
                }}}),
                "provider_auth_activate",
                &json!({"provider_id":"codex"}),
            )
            .await
            .unwrap();
        assert_eq!(runtime.active_ref(None, None), "openai-profile-two");
        runtime
            .operation(
                &config,
                "provider_auth_logout",
                &json!({"provider_id":"codex","account_ref":"openai-profile-one"}),
            )
            .await
            .unwrap();
        assert!(!first.exists());
        assert_eq!(runtime.active_ref(None, None), "openai-profile-two");
        assert_eq!(
            runtime.status("openai-profile-two").await.unwrap()["status"],
            "signed_in"
        );
    }

    #[tokio::test]
    async fn legacy_chatgpt_auth_file_remains_readable() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let auth_file = secure_chatgpt_auth_file(&runtime.root, "chatgpt-account", true).unwrap();
        assert_eq!(auth_file, runtime.root.join("chatgpt/auth.json"));
        write_private(
            &auth_file,
            &json!({"access_token":"synthetic-access-token","expires_at":4102444800_i64}),
        )
        .unwrap();
        assert_eq!(
            runtime.status("chatgpt-account").await.unwrap()["status"],
            "signed_in"
        );
        runtime
            .operation(
                &fixture_with_ref("chatgpt-account"),
                "provider_auth_logout",
                &json!({"provider_id":"codex","account_ref":"chatgpt-account"}),
            )
            .await
            .unwrap();
        assert!(!auth_file.exists());
    }

    fn fixture_with_ref(reference: &str) -> Value {
        json!({"providers":{"codex":{
            "x-young-router-provider-auth":{"kind":"openai_login","credential_ref":reference},
            "auth_accounts":[{"ref":reference,"enabled":true}]
        }}})
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn chatgpt_symlinks_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let outside = directory.path().join("outside.json");
        std::fs::write(&outside, "{}\n").unwrap();
        std::os::unix::fs::symlink(&outside, runtime.root.join("chatgpt/auth.json")).unwrap();
        assert!(runtime.status("chatgpt-account").await.is_err());

        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let outside = directory.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, runtime.root.join("chatgpt/profile")).unwrap();
        assert!(runtime.status("profile").await.is_err());
    }

    #[tokio::test]
    async fn status_names_the_account_its_credential_belongs_to() {
        use base64::Engine;
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::open(directory.path()).unwrap();
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"email":"person@example.com","sub":"secret-subject"}).to_string());
        let id_token = format!("header.{payload}.signature");
        runtime
            .write_credential(
                "openai-profile-identity",
                &json!({"access_token":"token","id_token":id_token,"expires_at":4102444800_i64}),
            )
            .unwrap();
        let status = runtime.status("openai-profile-identity").await.unwrap();
        assert_eq!(status["account"], "person@example.com");
        assert_eq!(status["status"], "signed_in");
        let serialized = status.to_string();
        assert!(!serialized.contains("secret-subject"));
        assert!(!serialized.contains("id_token"));
    }

    #[tokio::test]
    async fn status_refresh_backs_off_and_explicit_start_clears_the_refusal() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::{Json, Router, routing::post};
        use base64::Engine;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let allow = Arc::new(AtomicBool::new(false));
        let next_access = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(json!({"exp":chrono::Utc::now().timestamp()+3600}).to_string())
        );
        let next_id = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":"renewed-account"}})
                    .to_string()
            )
        );
        let state = (attempts.clone(), allow.clone(), next_access, next_id);
        let token_route = {
            let state = state.clone();
            move || {
                let state = state.clone();
                async move {
                    state.0.fetch_add(1, Ordering::SeqCst);
                    if state.1.load(Ordering::SeqCst) {
                        Json(json!({
                            "access_token":state.2,
                            "refresh_token":"rotated-refresh-token",
                            "id_token":state.3
                        }))
                        .into_response()
                    } else {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error":"invalid_grant"})),
                        )
                            .into_response()
                    }
                }
            }
        };
        let app = Router::new()
            .route("/oauth/token", post(token_route))
            .route(
                "/device",
                post(|| async {
                    Json(json!({"device_auth_id":"device-2","user_code":"CODE-2","interval":5}))
                }),
            )
            .route(
                "/poll",
                post(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({"error":"authorization_pending"})),
                    )
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::open(directory.path()).unwrap();
        runtime.token_url = format!("http://{address}/oauth/token");
        runtime.device_url = format!("http://{address}/device");
        runtime.device_poll_url = format!("http://{address}/poll");
        runtime
            .write_credential(
                "acct-1",
                &json!({
                    "access_token":"stale-access-token",
                    "refresh_token":"refused-refresh-token",
                    "expires_at":1
                }),
            )
            .unwrap();
        let status = runtime.status("acct-1").await.unwrap();
        assert_eq!(status["status"], "expired");
        assert_eq!(status["configured"], true);
        let deadline = Instant::now() + Duration::from_secs(2);
        while (attempts.load(Ordering::SeqCst) == 0
            || !runtime
                .refresh_failed_at
                .lock()
                .unwrap()
                .contains_key("acct-1"))
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.status("acct-1").await.unwrap()["status"], "expired");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        runtime
            .operation(
                &fixture(),
                "provider_auth_start",
                &json!({"provider_id":"codex","account_ref":"acct-1"}),
            )
            .await
            .unwrap();
        assert!(
            !runtime
                .refresh_failed_at
                .lock()
                .unwrap()
                .contains_key("acct-1")
        );
        allow.store(true, Ordering::SeqCst);
        let (access, account) = runtime.credential("acct-1").await.unwrap();
        assert!(access.contains(&state.2));
        assert_eq!(account.as_deref(), Some("renewed-account"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        runtime.credential("acct-1").await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.abort();
    }
}
