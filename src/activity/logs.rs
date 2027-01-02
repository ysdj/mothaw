use super::{Activity, DEFAULT_LOG_LIMIT, LogSession, Tab};
use crate::core::Failure;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{OnceLock, atomic::Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const MAX_READ_BYTES: usize = 16 * 1024 * 1024;
const MAX_VIEW_BYTES: usize = 3 * 1024 * 1024;
const MAX_LOG_LINES: usize = 100_000;
const REQUEST_PAGE_ROWS: usize = 300;
const PAGE_IDLE_RESET_SECONDS: f64 = 120.0;
const MAX_FILTER_CHARS: usize = 256;
const MAX_TEXT_LOG_CHARS: usize = 512;
const RECOVERY_HEARTBEAT_TTL_SECONDS: f64 = 45.0;
const SERVICE_REPEAT_WINDOW_SECONDS: f64 = 60.0;
const DEFAULT_REQUEST_STALE_SECONDS: f64 = 900.0;
const MAX_REQUEST_STALE_SECONDS: f64 = 86_400.0;
const MIN_LOG_MAX_BYTES: usize = 256 * 1024;
const DEFAULT_LOG_MAX_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_LOG_BACKUP_SEGMENTS: usize = 2;
const REQUEST_STALE_SECONDS_KEY: &str = "YOUNG_ROUTER_LOG_REQUEST_STALE_SECONDS";
const LOG_VIEW_LIMIT_KEY: &str = "YOUNG_ROUTER_LOG_VIEW_LIMIT";
const LOG_MAX_BYTES_KEY: &str = "YOUNG_ROUTER_LOG_MAX_BYTES";
const LOG_BACKUP_SEGMENTS_KEY: &str = "YOUNG_ROUTER_LOG_BACKUP_SEGMENTS";
const MENU_ACTIONS: &[&str] = &[
    "open-general-settings",
    "open-providers-models",
    "open-runtime-settings",
    "open-codex-settings",
    "open-claude-settings",
    "open-relay-accounts",
    "open-data-management",
    "open-logs",
    "toggle-autostart",
    "toggle-codex-model-catalog",
    "service-start",
    "service-stop",
    "service-restart",
    "service-reload",
    "service-health",
    "set-language-system",
    "set-language-en",
    "set-language-zh-Hans",
];
const LOG_TABS: &[&str] = &[
    "requests",
    "service",
    "actions",
    "route-trace",
    "recovery",
    "online-usage",
    "scheduled-tasks",
];
const LOG_TIME_KEYS: &[&str] = &[
    "ts",
    "timestamp",
    "time",
    "created_at",
    "updated_at",
    "checked_at",
    "heartbeat_at",
    "started_at",
];

fn expand_user(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    if raw == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_owned());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            return home.join(rest);
        }
    }
    path.to_owned()
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(|path| expand_user(&path))
}

pub(super) fn install_root(root: &Path) -> PathBuf {
    if root
        .file_name()
        .is_some_and(|name| name == ".litellm-runtime")
    {
        root.parent().unwrap_or(root).to_path_buf()
    } else {
        root.to_path_buf()
    }
}

fn runtime_directory(root: &Path) -> PathBuf {
    if root
        .file_name()
        .is_some_and(|name| name == ".litellm-runtime")
    {
        root.to_path_buf()
    } else {
        root.join(".litellm-runtime")
    }
}

pub(super) struct Paths {
    pub(super) config_path: PathBuf,
    pub(super) runtime_settings_path: PathBuf,
    pub(super) service_log: PathBuf,
    pub(super) actions_log: PathBuf,
    pub(super) recovery_path: PathBuf,
    pub(super) cooldowns_path: PathBuf,
}

impl Paths {
    pub(super) fn resolve(root: &Path) -> Self {
        let install = install_root(root);
        let runtime = runtime_directory(root);
        let candidates = if root
            .file_name()
            .is_some_and(|name| name == ".litellm-runtime")
        {
            vec![
                install.join("router.yaml"),
                root.join("config.yaml"),
                install.join("config.yaml"),
            ]
        } else {
            vec![root.join("config.yaml"), root.join("router.yaml")]
        };
        let config_path = candidates
            .iter()
            .find(|path| path.is_file())
            .cloned()
            .unwrap_or_else(|| {
                if root
                    .file_name()
                    .is_some_and(|name| name == ".litellm-runtime")
                {
                    install.join("router.yaml")
                } else {
                    root.join("config.yaml")
                }
            });
        let runtime_settings_path = env_path("YOUNG_ROUTER_RUNTIME_SETTINGS_FILE")
            .unwrap_or_else(|| install.join("runtime-settings.env"));
        let recovery_path = env_path("YOUNG_ROUTER_ROUTE_RECOVERY_STATE_FILE")
            .unwrap_or_else(|| runtime.join("route-recovery-state.json"));
        let cooldowns_path = env_path("YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FILE")
            .unwrap_or_else(|| runtime.join("deployment-cooldowns.json"));
        Self {
            config_path,
            runtime_settings_path,
            service_log: install.join("server.log"),
            actions_log: install.join("actions.log"),
            recovery_path,
            cooldowns_path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SourceCursor {
    Missing,
    File {
        dev: u64,
        ino: u64,
        mtime_ns: i128,
        size: u64,
    },
    Records {
        seq: i64,
        count: usize,
    },
    State {
        recovery: Option<i64>,
        cooldown: Option<i64>,
    },
}

#[derive(Clone, Debug)]
struct FileCursor {
    valid: bool,
    dev: u64,
    ino: u64,
    mtime_ns: i128,
    size: u64,
}

impl FileCursor {
    fn missing() -> Self {
        Self {
            valid: false,
            dev: 0,
            ino: 0,
            mtime_ns: 0,
            size: 0,
        }
    }

    fn source_cursor(&self) -> SourceCursor {
        if self.valid {
            SourceCursor::File {
                dev: self.dev,
                ino: self.ino,
                mtime_ns: self.mtime_ns,
                size: self.size,
            }
        } else {
            SourceCursor::Missing
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigSignature {
    path: String,
    dev: u64,
    ino: u64,
    mtime_ns: i128,
    size: u64,
    exists: bool,
}

impl ConfigSignature {
    fn value(&self) -> Value {
        json!([
            self.path,
            self.exists.then_some(self.dev),
            self.exists.then_some(self.ino),
            self.exists.then_some(self.mtime_ns.to_string()),
            self.exists.then_some(self.size),
        ])
    }
}

#[derive(Clone)]
pub(super) struct RuntimeSettingsCache {
    signature: Option<(i128, u64)>,
    line_limit: usize,
    stale_seconds: f64,
    log_max_bytes: Option<usize>,
    backup_segments: Option<usize>,
}

impl Default for RuntimeSettingsCache {
    fn default() -> Self {
        Self {
            signature: None,
            line_limit: DEFAULT_LOG_LIMIT,
            stale_seconds: DEFAULT_REQUEST_STALE_SECONDS,
            log_max_bytes: Some(DEFAULT_LOG_MAX_BYTES),
            backup_segments: Some(DEFAULT_LOG_BACKUP_SEGMENTS),
        }
    }
}

pub(super) struct RequestTail {
    signature: ConfigSignature,
    seq: i64,
    page_rows: usize,
    cleared_seq: i64,
    oldest_seq: i64,
    entries: Vec<(i64, Value)>,
}

pub(super) struct TraceTail {
    key: Value,
    dev: u64,
    ino: u64,
    offset: u64,
    records: Vec<Value>,
}

#[derive(Clone)]
struct TabState {
    filter: String,
    time_zone: Option<chrono_tz::Tz>,
    limit: usize,
    page_rows: usize,
    paused: bool,
    cleared: bool,
    clear_cursor: Option<SourceCursor>,
    source_signature: Option<Value>,
    last_log: Option<std::sync::Arc<Value>>,
}

fn epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn metadata_stamp(path: &Path) -> (i128, u64) {
    match fs::metadata(path) {
        Ok(details) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                (
                    details.mtime() as i128 * 1_000_000_000 + details.mtime_nsec() as i128,
                    details.len(),
                )
            }
            #[cfg(not(unix))]
            {
                (
                    details
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|time| time.as_nanos() as i128)
                        .unwrap_or(0),
                    details.len(),
                )
            }
        }
        Err(_) => (-1, 0),
    }
}

fn file_cursor(path: &Path) -> Result<FileCursor, Failure> {
    match fs::symlink_metadata(path) {
        Ok(details) if details.file_type().is_symlink() || !details.file_type().is_file() => {
            Ok(FileCursor::missing())
        }
        Ok(details) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Ok(FileCursor {
                    valid: true,
                    dev: details.dev(),
                    ino: details.ino(),
                    mtime_ns: details.mtime() as i128 * 1_000_000_000
                        + details.mtime_nsec() as i128,
                    size: details.len(),
                })
            }
            #[cfg(not(unix))]
            {
                Ok(FileCursor {
                    valid: true,
                    dev: 0,
                    ino: 0,
                    mtime_ns: details
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|time| time.as_nanos() as i128)
                        .unwrap_or(0),
                    size: details.len(),
                })
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileCursor::missing()),
        Err(_) => Err(("logs_unavailable", "Log source is unavailable")),
    }
}

fn configuration_signature(path: &Path) -> ConfigSignature {
    match fs::metadata(path) {
        Ok(details) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ConfigSignature {
                    path: path.to_string_lossy().into_owned(),
                    dev: details.dev(),
                    ino: details.ino(),
                    mtime_ns: details.mtime() as i128 * 1_000_000_000
                        + details.mtime_nsec() as i128,
                    size: details.len(),
                    exists: true,
                }
            }
            #[cfg(not(unix))]
            {
                ConfigSignature {
                    path: path.to_string_lossy().into_owned(),
                    dev: 0,
                    ino: 0,
                    mtime_ns: details
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|time| time.as_nanos() as i128)
                        .unwrap_or(0),
                    size: details.len(),
                    exists: true,
                }
            }
        }
        Err(_) => ConfigSignature {
            path: path.to_string_lossy().into_owned(),
            dev: 0,
            ino: 0,
            mtime_ns: 0,
            size: 0,
            exists: false,
        },
    }
}

fn string_value(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn mapping_value(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn first_truthy<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    values
        .iter()
        .copied()
        .find(|value| value.is_some_and(|value| truthy(Some(value))))
        .flatten()
}

fn exception_mapping(raw: &Map<String, Value>) -> Option<&Map<String, Value>> {
    if truthy(raw.get("exception")) {
        mapping_value(raw.get("exception"))
    } else {
        mapping_value(raw.get("error"))
    }
}

fn route_key_value(value: &str, name: &str) -> String {
    static ROUTE_PART: OnceLock<Regex> = OnceLock::new();
    let regex =
        ROUTE_PART.get_or_init(|| Regex::new(r"(?:^|/)\s*([A-Za-z_][A-Za-z0-9_]*)\s*=").unwrap());
    let matches: Vec<(usize, usize, &str)> = regex
        .captures_iter(value)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            let key = captures.get(1)?;
            Some((whole.start(), whole.end(), key.as_str()))
        })
        .collect();
    for (index, (_, end, key)) in matches.iter().enumerate() {
        if *key != name {
            continue;
        }
        let value_end = matches.get(index + 1).map_or(value.len(), |next| next.0);
        return value[*end..value_end].trim().to_owned();
    }
    String::new()
}

fn public_model_from_route_key(value: &str) -> String {
    route_key_value(value, "model")
}

fn upstream_model_name(value: &str) -> String {
    let model = value.trim();
    model
        .split_once('/')
        .map_or(
            model,
            |(_, tail)| {
                if tail.trim().is_empty() { model } else { tail }
            },
        )
        .trim()
        .to_owned()
}

fn matches_upstream_model(public_model: &str, upstream_model: &str) -> bool {
    let public = public_model.trim();
    let upstream = upstream_model.trim();
    if public.is_empty() || upstream.is_empty() {
        return false;
    }
    public == upstream
        || upstream
            .split_once('/')
            .is_some_and(|(_, unprefixed)| public == unprefixed)
}

fn python_float_repr(value: f64) -> String {
    let rendered = format!("{value}");
    if rendered.contains('.') || rendered.contains('e') || rendered.contains('E') {
        rendered
    } else {
        format!("{rendered}.0")
    }
}

fn normalized_order(value: &Value) -> String {
    let text = string_value(Some(value));
    if text.is_empty() {
        return String::new();
    }
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(python_float_repr)
        .unwrap_or_default()
}

fn normalize_key(key: &str) -> String {
    let mut normalized = String::new();
    let mut previous = None;
    for character in key.trim().chars() {
        if character.is_ascii_uppercase()
            && previous
                .is_some_and(|value: char| value.is_ascii_lowercase() || value.is_ascii_digit())
            && !normalized.ends_with('_')
        {
            normalized.push('_');
        }
        normalized.push(if character == '-' {
            '_'
        } else {
            character.to_ascii_lowercase()
        });
        previous = Some(character);
    }
    normalized
}

fn token_quantity_key(text: &str) -> bool {
    if !text.contains("token") {
        return false;
    }
    let parts: Vec<&str> = text
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    if parts
        .iter()
        .any(|part| matches!(*part, "budget" | "count" | "limit" | "max" | "min"))
    {
        return true;
    }
    if parts
        .last()
        .is_some_and(|part| matches!(*part, "ms" | "milliseconds" | "seconds" | "secs" | "s"))
        && parts
            .iter()
            .any(|part| matches!(*part, "first" | "latency"))
    {
        return true;
    }
    parts.len() >= 2
        && parts[parts.len() - 1] == "tokens"
        && matches!(
            parts[parts.len() - 2],
            "actual"
                | "cache"
                | "cached"
                | "completion"
                | "creation"
                | "image"
                | "input"
                | "long"
                | "output"
                | "prompt"
                | "read"
                | "reasoning"
                | "short"
                | "stream"
                | "target"
                | "text"
                | "thought"
                | "thoughts"
                | "total"
                | "write"
        )
}

pub(crate) fn is_secret_key(key: &str) -> bool {
    let text = normalize_key(key);
    if matches!(
        text.as_str(),
        "key_name"
            | "key_names"
            | "api_key_name"
            | "api_key_names"
            | "key_id"
            | "key_ids"
            | "credential_store"
            | "remember_password"
            | "password_saved"
            | "cached_tokens"
            | "token_generation_start_ms"
            | "token_generation_end_ms"
            | "completion_tokens"
            | "input_tokens"
            | "output_tokens"
            | "prompt_tokens"
            | "reasoning_tokens"
            | "total_tokens"
    ) || text.ends_with("_configured")
        || text.ends_with("_present")
        || text.ends_with("_exists")
        || token_quantity_key(&text)
    {
        return false;
    }
    const MARKERS: &[&str] = &[
        "api_key",
        "apikey",
        "auth_token",
        "authorization",
        "credential",
        "password",
        "passwd",
        "private_key",
        "secret",
        "token",
    ];
    MARKERS
        .iter()
        .any(|marker| text == *marker || text.contains(marker))
}

pub(crate) fn is_path_key(key: &str) -> bool {
    let text = normalize_key(key);
    const MARKERS: &[&str] = &[
        "path",
        "directory",
        "dirname",
        "filename",
        "file",
        "cwd",
        "root",
    ];
    MARKERS
        .iter()
        .any(|marker| text == *marker || text.ends_with(&format!("_{marker}")))
}

fn is_raw_document_key(key: &str) -> bool {
    matches!(
        normalize_key(key).as_str(),
        "raw"
            | "raw_text"
            | "raw_json"
            | "config_text"
            | "auth_text"
            | "settings_text"
            | "source_text"
            | "document"
            | "config_document"
            | "private_path"
            | "file_path"
    )
}

fn redact_key_value_text(value: &str) -> String {
    static KEY_VALUE: OnceLock<Regex> = OnceLock::new();
    let regex = KEY_VALUE.get_or_init(|| {
        Regex::new(
            r##"(?i)(?P<prefix>(?P<key>"[A-Za-z][A-Za-z0-9_-]*"|'[A-Za-z][A-Za-z0-9_-]*'|[A-Za-z][A-Za-z0-9_-]*)\s*[=:]\s*)(?P<bearer>bearer\s+)?(?P<value>"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,;}&\]\)]+)"##,
        )
        .unwrap()
    });
    regex
        .replace_all(value, |captures: &regex::Captures| {
            let whole = captures.get(0).map_or("", |item| item.as_str());
            let prefix = captures.name("prefix").map_or("", |item| item.as_str());
            let key = captures
                .name("key")
                .map_or("", |item| item.as_str())
                .trim_matches(['"', '\'']);
            let raw_value = captures.name("value").map_or("", |item| item.as_str());
            if is_secret_key(key) {
                let bearer = if captures.name("bearer").is_some() {
                    "Bearer "
                } else {
                    ""
                };
                return format!("{prefix}{bearer}configured");
            }
            let nested = redact_key_value_text(raw_value);
            if nested != raw_value {
                format!("{prefix}{nested}")
            } else {
                whole.to_owned()
            }
        })
        .into_owned()
}

fn redact_url_text(value: &str) -> String {
    static URL_IN_TEXT: OnceLock<Regex> = OnceLock::new();
    let regex = URL_IN_TEXT.get_or_init(|| Regex::new(r"https?://[^\s,;]+").unwrap());
    regex
        .replace_all(value, |captures: &regex::Captures| {
            let raw = captures.get(0).map_or("", |item| item.as_str());
            let Ok(mut url) = reqwest::Url::parse(raw) else {
                return raw.to_owned();
            };
            let _ = url.set_password(None);
            if !url.username().is_empty() {
                let _ = url.set_username("");
            }
            if url.query().is_some() {
                let query: Vec<(String, String)> = url
                    .query_pairs()
                    .map(|(key, value)| {
                        let lowered = key.to_lowercase();
                        let sensitive = [
                            "key",
                            "token",
                            "secret",
                            "password",
                            "passwd",
                            "credential",
                            "auth",
                        ]
                        .iter()
                        .any(|marker| lowered.contains(marker));
                        (
                            key.into_owned(),
                            if sensitive {
                                "configured".to_owned()
                            } else {
                                value.into_owned()
                            },
                        )
                    })
                    .collect();
                url.query_pairs_mut().clear().extend_pairs(query);
            }
            url.to_string()
        })
        .into_owned()
}

fn redact_paths(value: &str) -> String {
    static ABSOLUTE_PATH: OnceLock<Regex> = OnceLock::new();
    let regex = ABSOLUTE_PATH.get_or_init(|| Regex::new(r"/(?:[^\s/:]+/)+[^\s]+").unwrap());
    let mut output = String::with_capacity(value.len());
    let mut copied = 0;
    for found in regex.find_iter(value) {
        let blocked = value[..found.start()]
            .chars()
            .next_back()
            .is_some_and(|character| {
                character.is_ascii_alphanumeric() || character == ':' || character == '/'
            });
        if blocked {
            continue;
        }
        output.push_str(&value[copied..found.start()]);
        output.push_str("<private-path>");
        copied = found.end();
    }
    output.push_str(&value[copied..]);
    output
}

pub(crate) fn redact_text(value: &str) -> String {
    static CREDENTIAL: OnceLock<Regex> = OnceLock::new();
    static BEARER: OnceLock<Regex> = OnceLock::new();
    let credential = CREDENTIAL.get_or_init(|| {
        Regex::new(r"(?i)\b(?:bearer\s+)?(?:sk|key|token)-[A-Za-z0-9._~-]{8,}\b").unwrap()
    });
    let bearer =
        BEARER.get_or_init(|| Regex::new(r"(?i)\b(?:bearer\s+)[A-Za-z0-9._~-]{8,}\b").unwrap());
    let mut text = value.to_owned();
    if text.contains('-') {
        text = credential.replace_all(&text, "configured").into_owned();
    }
    if text.to_lowercase().contains("bearer") {
        text = bearer.replace_all(&text, "Bearer configured").into_owned();
    }
    if text.contains("http") {
        text = redact_url_text(&text);
    }
    if text.contains('=') || text.contains(':') {
        text = redact_key_value_text(&text);
    }
    text = redact_paths(&text);
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_TEXT_LOG_CHARS).collect()
}

fn safe_scalar(value: Option<&Value>, limit: usize) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Bool(value)) => Value::Bool(*value),
        Some(Value::Number(value)) => Value::Number(value.clone()),
        Some(Value::String(value)) => {
            Value::String(redact_text(value).chars().take(limit).collect::<String>())
        }
        _ => Value::Null,
    }
}

pub(crate) fn safe_public_value(value: &Value) -> Value {
    // Log rows repeat the same column names. Keep classifications local to this response.
    redact_value(value, &mut std::collections::HashMap::new())
}

#[derive(Clone, Copy)]
enum LogField {
    Document,
    Sensitive,
    Public,
}

fn redact_value<'a>(
    value: &'a Value,
    fields: &mut std::collections::HashMap<&'a str, LogField>,
) -> Value {
    match value {
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|item| redact_value(item, fields))
                .collect(),
        ),
        Value::Object(values) => {
            let mut result = Map::new();
            for (key, item) in values {
                let field = *fields.entry(key.as_str()).or_insert_with(|| {
                    if is_raw_document_key(key) {
                        LogField::Document
                    } else if is_secret_key(key) || is_path_key(key) {
                        LogField::Sensitive
                    } else {
                        LogField::Public
                    }
                });
                let sanitized = if matches!(field, LogField::Public) {
                    redact_value(item, fields)
                } else if item.is_null()
                    || item.as_str().is_some_and(str::is_empty)
                    || item == &Value::Bool(false)
                    || item.as_f64().is_some_and(|number| number == 0.0)
                    || item.as_array().is_some_and(Vec::is_empty)
                    || item.as_object().is_some_and(Map::is_empty)
                {
                    item.clone()
                } else if matches!(field, LogField::Sensitive) && item.is_array() {
                    json!(["configured"])
                } else {
                    Value::String("configured".into())
                };
                result.insert(key.clone(), sanitized);
            }
            Value::Object(result)
        }
        Value::String(value) => Value::String(redact_text(value)),
        _ => value.clone(),
    }
}

fn parse_runtime_settings(raw: &str) -> Option<(usize, f64, Option<usize>, Option<usize>)> {
    let mut line_limit = DEFAULT_LOG_LIMIT;
    let mut stale_seconds = DEFAULT_REQUEST_STALE_SECONDS;
    let mut max_bytes = Some(DEFAULT_LOG_MAX_BYTES);
    let mut backup_segments = Some(DEFAULT_LOG_BACKUP_SEGMENTS);
    let mut seen = HashSet::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        let key = key.trim();
        let value = value.trim();
        if !seen.insert(key.to_owned()) {
            return None;
        }
        match key {
            LOG_VIEW_LIMIT_KEY => {
                if value.is_empty() || !value.chars().all(|character| character.is_ascii_digit()) {
                    return None;
                }
                let parsed = value.parse::<u128>().ok()?;
                if !(100..=MAX_LOG_LINES as u128).contains(&parsed) {
                    return None;
                }
                line_limit = parsed as usize;
            }
            REQUEST_STALE_SECONDS_KEY => {
                if value.is_empty()
                    || !value
                        .chars()
                        .all(|character| character.is_ascii_digit() || character == '.')
                    || value.matches('.').count() > 1
                    || value == "."
                {
                    return None;
                }
                let parsed = value.parse::<f64>().ok()?;
                if !parsed.is_finite() || parsed < 0.0 || parsed > MAX_REQUEST_STALE_SECONDS {
                    return None;
                }
                stale_seconds = parsed;
            }
            LOG_MAX_BYTES_KEY => {
                if value.is_empty() || !value.chars().all(|character| character.is_ascii_digit()) {
                    return None;
                }
                let parsed = value.parse::<u128>().ok()?;
                if parsed < MIN_LOG_MAX_BYTES as u128 || parsed > 100u128 * 1024 * 1024 {
                    return None;
                }
                max_bytes = Some(parsed as usize);
            }
            LOG_BACKUP_SEGMENTS_KEY => {
                if value.is_empty() || !value.chars().all(|character| character.is_ascii_digit()) {
                    return None;
                }
                let parsed = value.parse::<i64>().ok()?;
                if !(1..=8).contains(&parsed) {
                    return None;
                }
                backup_segments = Some(parsed as usize);
            }
            _ => {}
        }
    }
    Some((line_limit, stale_seconds, max_bytes, backup_segments))
}

impl Activity {
    fn refresh_runtime_settings(&self) -> RuntimeSettingsCache {
        let signature = metadata_stamp(&self.runtime_settings_path);
        let mut cache = self.runtime_settings.lock().unwrap();
        if cache.signature == Some(signature) {
            return cache.clone();
        }
        cache.signature = Some(signature);
        let parsed = match fs::read_to_string(&self.runtime_settings_path) {
            Ok(raw) => parse_runtime_settings(&raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parse_runtime_settings("")
            }
            Err(_) => None,
        };
        if let Some((line_limit, stale_seconds, max_bytes, backup_segments)) = parsed {
            cache.line_limit = line_limit;
            cache.stale_seconds = stale_seconds;
            cache.log_max_bytes = max_bytes;
            cache.backup_segments = backup_segments;
        } else {
            cache.line_limit = DEFAULT_LOG_LIMIT;
            cache.stale_seconds = DEFAULT_REQUEST_STALE_SECONDS;
            cache.log_max_bytes = None;
            cache.backup_segments = None;
        }
        cache.clone()
    }

    fn line_limit(&self, tab: &Tab) -> usize {
        if tab.limit > 0 {
            tab.limit
        } else {
            self.refresh_runtime_settings().line_limit
        }
    }

    fn previous_path(&self, path: &Path) -> PathBuf {
        let mut name = path
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_default();
        name.push(".1");
        path.with_file_name(name)
    }
}

fn decode_lines(data: &[u8]) -> Vec<String> {
    if data.is_empty() {
        return Vec::new();
    }
    String::from_utf8_lossy(data)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn read_bounded_file(
    path: &Path,
    maximum_read_bytes: usize,
    line_limit: Option<usize>,
) -> Result<Vec<String>, Failure> {
    let details = match fs::symlink_metadata(path) {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(("logs_unavailable", "Log source is unavailable")),
    };
    if details.file_type().is_symlink() || !details.file_type().is_file() {
        return Err(("logs_unavailable", "Log source is unavailable"));
    }
    let size = details.len();
    let file = File::open(path).map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    let mut reader = BufReader::new(file);
    if size > maximum_read_bytes as u64 {
        reader
            .seek(SeekFrom::Start(size - maximum_read_bytes as u64))
            .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
        let mut skipped = Vec::new();
        reader
            .read_until(b'\n', &mut skipped)
            .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    }
    let mut data = Vec::new();
    reader
        .take(maximum_read_bytes as u64)
        .read_to_end(&mut data)
        .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    let mut lines = decode_lines(&data);
    if let Some(limit) = line_limit {
        if lines.len() > limit {
            lines = lines[lines.len() - limit..].to_vec();
        }
    }
    Ok(lines)
}

fn read_segment_tail(
    source: &Path,
    budget: usize,
    _maximum_read_bytes: usize,
) -> Result<(Vec<String>, usize), Failure> {
    let details = match fs::symlink_metadata(source) {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), 0));
        }
        Err(_) => return Err(("logs_unavailable", "Log source is unavailable")),
    };
    if details.file_type().is_symlink() || !details.file_type().is_file() {
        return Err(("logs_unavailable", "Log source is unavailable"));
    }
    let size = details.len();
    let read_bytes = size.min(budget as u64) as usize;
    if read_bytes == 0 {
        return Ok((Vec::new(), 0));
    }
    let file = File::open(source).map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    let mut reader = BufReader::new(file);
    let start = size - read_bytes as u64;
    if start > 0 {
        reader
            .seek(SeekFrom::Start(start - 1))
            .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
        let mut boundary = [0u8; 1];
        reader
            .read_exact(&mut boundary)
            .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
        if boundary[0] != b'\n' {
            let mut skipped = Vec::new();
            reader
                .read_until(b'\n', &mut skipped)
                .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
        }
    }
    let mut data = Vec::new();
    reader
        .take(read_bytes as u64)
        .read_to_end(&mut data)
        .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    Ok((decode_lines(&data), read_bytes))
}

fn read_current_and_previous_lines(
    path: &Path,
    maximum_read_bytes: usize,
) -> Result<Vec<String>, Failure> {
    let previous = {
        let mut name = path
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_default();
        name.push(".1");
        path.with_file_name(name)
    };
    let mut remaining = maximum_read_bytes;
    let mut segments: Vec<Vec<String>> = Vec::new();
    for source in [path, previous.as_path()] {
        if remaining == 0 {
            break;
        }
        let (lines, consumed) = read_segment_tail(source, remaining, maximum_read_bytes)?;
        remaining = remaining.saturating_sub(consumed);
        segments.push(lines);
    }
    let mut output = Vec::new();
    for segment in segments.into_iter().rev() {
        output.extend(segment);
    }
    Ok(output)
}

fn read_lines_since(
    path: &Path,
    offset: u64,
    maximum_read_bytes: usize,
    line_limit: Option<usize>,
) -> Result<Vec<String>, Failure> {
    let details = match fs::symlink_metadata(path) {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(("logs_unavailable", "Log source is unavailable")),
    };
    if details.file_type().is_symlink() || !details.file_type().is_file() {
        return Err(("logs_unavailable", "Log source is unavailable"));
    }
    let size = details.len();
    if offset >= size {
        return Ok(Vec::new());
    }
    let start = if size - offset > maximum_read_bytes as u64 {
        size - maximum_read_bytes as u64
    } else {
        offset
    };
    let file = File::open(path).map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    let mut reader = BufReader::new(file);
    if start > 0 {
        reader
            .seek(SeekFrom::Start(start - 1))
            .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
        let mut boundary = [0u8; 1];
        reader
            .read_exact(&mut boundary)
            .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
        if boundary[0] != b'\n' {
            let mut skipped = Vec::new();
            reader
                .read_until(b'\n', &mut skipped)
                .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
        }
    }
    let mut data = Vec::new();
    reader
        .take(maximum_read_bytes as u64)
        .read_to_end(&mut data)
        .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    let mut lines = decode_lines(&data);
    if let Some(limit) = line_limit {
        if lines.len() > limit {
            lines = lines[lines.len() - limit..].to_vec();
        }
    }
    Ok(lines)
}

fn read_appended_lines(
    path: &Path,
    offset: u64,
    maximum_read_bytes: usize,
) -> Result<(Vec<String>, u64), Failure> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), offset));
        }
        Err(_) => return Err(("logs_unavailable", "Log source is unavailable")),
    };
    let mut reader = BufReader::new(file);
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    let mut data = Vec::new();
    reader
        .take(maximum_read_bytes as u64)
        .read_to_end(&mut data)
        .map_err(|_| ("logs_unavailable", "Log source is unavailable"))?;
    let Some(last_newline) = data.iter().rposition(|byte| *byte == b'\n') else {
        return Ok((
            Vec::new(),
            if data.len() >= maximum_read_bytes {
                offset + data.len() as u64
            } else {
                offset
            },
        ));
    };
    let end = last_newline + 1;
    Ok((decode_lines(&data[..end]), offset + end as u64))
}

fn parse_timestamp_number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => None,
        Value::Number(number) => {
            let number = number.as_f64()?;
            if !number.is_finite() {
                return None;
            }
            Some(if number.abs() >= 100_000_000_000.0 {
                number / 1000.0
            } else {
                number
            })
        }
        Value::String(raw) => {
            let text = raw.trim();
            if text.is_empty() {
                return None;
            }
            let numeric_text = if let Some((whole, fraction)) = text.split_once('.') {
                !whole.is_empty()
                    && !fraction.is_empty()
                    && whole.chars().all(|character| character.is_ascii_digit())
                    && fraction.chars().all(|character| character.is_ascii_digit())
            } else {
                !text.is_empty() && text.chars().all(|character| character.is_ascii_digit())
            };
            if numeric_text {
                let number = text.parse::<f64>().ok()?;
                if !number.is_finite() {
                    return None;
                }
                return Some(if number.abs() >= 100_000_000_000.0 {
                    number / 1000.0
                } else {
                    number
                });
            }
            if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(text).or_else(|_| {
                chrono::DateTime::parse_from_str(
                    &text.replacen(' ', "T", 1),
                    "%Y-%m-%dT%H:%M:%S%.f%z",
                )
            }) {
                return Some(parsed.timestamp_millis() as f64 / 1000.0);
            }
            use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
            for format in [
                "%Y-%m-%dT%H:%M:%S%.f",
                "%Y-%m-%d %H:%M:%S%.f",
                "%Y-%m-%dT%H:%M%.f",
                "%Y-%m-%d %H:%M%.f",
            ] {
                if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
                    if let Some(local) = Local.from_local_datetime(&parsed).earliest() {
                        return Some(local.timestamp_millis() as f64 / 1000.0);
                    }
                }
            }
            if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
                let parsed = date.and_hms_opt(0, 0, 0)?;
                if let Some(local) = Local.from_local_datetime(&parsed).earliest() {
                    return Some(local.timestamp_millis() as f64 / 1000.0);
                }
            }
            None
        }
    }
}

fn leading_timestamp(line: &str) -> String {
    static LEADING: OnceLock<Regex> = OnceLock::new();
    let regex = LEADING.get_or_init(|| {
        Regex::new(
            r"^(?:\[(?P<bracket>[^\]]+)\]\s*|(?:Updated\s+)?(?P<iso>\d{4}-\d{2}-\d{2}[T ][^\s]+)\s*)",
        )
        .unwrap()
    });
    let Some(captures) = regex.captures(line.trim()) else {
        return String::new();
    };
    let candidate = captures
        .name("bracket")
        .or_else(|| captures.name("iso"))
        .map_or("", |item| item.as_str());
    if parse_timestamp_number(&Value::String(candidate.to_owned())).is_some() {
        candidate.to_owned()
    } else {
        String::new()
    }
}

fn record_timestamp(record: &Value) -> Option<f64> {
    if let Some(object) = record.as_object() {
        return LOG_TIME_KEYS
            .iter()
            .find_map(|key| object.get(*key).and_then(parse_timestamp_number));
    }
    record
        .as_str()
        .and_then(|line| parse_timestamp_number(&Value::String(leading_timestamp(line))))
}

pub(super) fn filter_time_zone(payload: &Value) -> Result<Option<chrono_tz::Tz>, Failure> {
    payload
        .get("time_zone")
        .map(|zone| {
            zone.as_str()
                .and_then(|name| name.parse().ok())
                .ok_or(("invalid_filter", "Log time zone is invalid"))
        })
        .transpose()
}

fn local_timestamp_text(timestamp: f64, zone: Option<chrono_tz::Tz>) -> Option<String> {
    let utc = chrono::DateTime::from_timestamp(timestamp.floor() as i64, 0)?;
    let local = match zone {
        Some(zone) => utc.with_timezone(&zone).naive_local(),
        None => utc.with_timezone(&chrono::Local).naive_local(),
    };
    Some(local.format("%Y-%m-%d %H:%M:%S").to_string())
}

fn sort_records_by_time(mut records: Vec<Value>) -> Vec<Value> {
    let mut decorated: Vec<(Option<f64>, usize, Value)> = records
        .drain(..)
        .enumerate()
        .map(|(index, record)| (record_timestamp(&record), index, record))
        .collect();
    decorated.sort_by(|left, right| {
        left.0
            .is_none()
            .cmp(&right.0.is_none())
            .then_with(|| left.0.unwrap_or(0.0).total_cmp(&right.0.unwrap_or(0.0)))
            .then_with(|| left.1.cmp(&right.1))
    });
    decorated.into_iter().map(|(_, _, record)| record).collect()
}

fn canonical_json_text(value: &Value) -> String {
    render_json_text(value, &|_, _| None)
}

fn render_json_text(
    value: &Value,
    render_field: &impl Fn(&str, &Value) -> Option<String>,
) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value).unwrap_or_default(),
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(|value| render_json_text(value, render_field))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(values) => {
            let mut keys: Vec<&String> = values.keys().collect();
            keys.sort();
            format!(
                "{{{}}}",
                keys.into_iter()
                    .map(|key| format!(
                        "{}: {}",
                        serde_json::to_string(key).unwrap_or_default(),
                        render_field(key, &values[key])
                            .unwrap_or_else(|| render_json_text(&values[key], render_field))
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }
}

fn mode_named_by_filter(needle: &str) -> Option<bool> {
    match needle {
        "流式" | "streaming" => Some(true),
        "非流式" | "non-streaming" => Some(false),
        _ => None,
    }
}

pub(crate) fn matches_log_text(record: &Value, needle: &str, zone: Option<chrono_tz::Tz>) -> bool {
    // The filter searches the reader's clock, including on the day either side of midnight.
    let text = if !needle.bytes().any(|b| b.is_ascii_digit()) {
        canonical_json_text(record)
    } else if let Some(line) = record.as_str() {
        let stamp = leading_timestamp(line);
        match parse_timestamp_number(&Value::String(stamp.clone()))
            .and_then(|time| local_timestamp_text(time, zone))
        {
            Some(local) => line.replacen(&stamp, &local, 1),
            None => line.to_owned(),
        }
    } else {
        render_json_text(record, &|key, value| {
            if !LOG_TIME_KEYS.contains(&key)
                && !matches!(key, "settled_at" | "finished_at" | "first_stream_output_at")
            {
                return None;
            }
            let local = local_timestamp_text(parse_timestamp_number(value)?, zone)?;
            Some(format!("\"{local}\""))
        })
    };
    text.to_lowercase().contains(needle)
}

fn record_matches_filter(
    record: &Value,
    needle: &str,
    tab: &str,
    time_zone: Option<chrono_tz::Tz>,
) -> bool {
    if tab == "requests"
        && matches!(
            needle,
            "非流式转流式" | "非流转流" | "非流式→流式" | "auto-stream"
        )
    {
        return record["stream"] == false && record["upstream_stream"] == true;
    }
    if matches_log_text(record, needle, time_zone) {
        return true;
    }
    let Some(mode) = mode_named_by_filter(needle) else {
        return false;
    };
    if tab == "requests" {
        return record.get("stream").and_then(Value::as_bool) == Some(mode);
    }
    if tab == "route-trace" {
        let expected = if mode { "stream=true" } else { "stream=false" };
        return record
            .get("detail")
            .and_then(Value::as_str)
            .is_some_and(|detail| detail.contains(expected));
    }
    false
}

fn redact_service_text(value: &str) -> String {
    redact_text(value)
}

fn is_service_noise(line: &str) -> bool {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    static DASHES: OnceLock<Regex> = OnceLock::new();
    static ART: OnceLock<Regex> = OnceLock::new();
    static BARE_SLASH: OnceLock<Regex> = OnceLock::new();
    static BARE_MODEL: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| Regex::new(r"^(?:\[[^\]]+\]\s*)+").unwrap());
    let message = prefix.replace(line, "").trim().to_owned();
    if message.is_empty() {
        return true;
    }
    let lowered = message.to_lowercase();
    if lowered.contains("github.com/berriai/litellm/issues/new")
        || lowered.starts_with("thank you for using litellm")
        || lowered.starts_with("give feedback / get help")
        || lowered.starts_with("litellm: proxy initialized with config")
    {
        return true;
    }
    if message.starts_with('#') && message.ends_with('#') {
        return true;
    }
    let dashes = DASHES.get_or_init(|| Regex::new(r"^[#_|/\\=+* .:-]+$").unwrap());
    if dashes.is_match(&message) {
        return true;
    }
    let art = ART.get_or_init(|| Regex::new(r"[█▀▄▌▐░▒▓╔╗╚╝║═╠╣╦╩╬┌┐└┘├┤┬┴┼─]").unwrap());
    if art.is_match(&message) {
        return true;
    }
    let slash =
        BARE_SLASH.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.:/-]+$").unwrap());
    if slash.is_match(&message) {
        return true;
    }
    let bare = BARE_MODEL.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.\-]{1,128}$").unwrap());
    bare.is_match(&message)
}

fn strip_ansi(line: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    let regex = ANSI.get_or_init(|| {
        Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\))").unwrap()
    });
    regex.replace_all(line, "").into_owned()
}

fn service_continuation(line: &str) -> String {
    static LEADING: OnceLock<Regex> = OnceLock::new();
    let regex = LEADING.get_or_init(|| {
        Regex::new(
            r"^(?:\[(?P<bracket>[^\]]+)\]\s*|(?:Updated\s+)?(?P<iso>\d{4}-\d{2}-\d{2}[T ][^\s]+)\s*)",
        )
        .unwrap()
    });
    let stripped = line.trim();
    let Some(found) = regex.find(stripped) else {
        return stripped.to_owned();
    };
    stripped[found.end()..].trim().to_owned()
}

fn looks_like_traceback_continuation(line: &str) -> bool {
    static CONTINUATION: OnceLock<Regex> = OnceLock::new();
    let regex = CONTINUATION.get_or_init(|| {
        Regex::new(
            r#"^(?:File "|self\.|raise\b|return\b|if\b|elif\b|else\b|for\b|while\b|try\b|except\b|finally\b|[\^~]+$)"#,
        )
        .unwrap()
    });
    regex.is_match(&service_continuation(line).trim().to_lowercase())
}

fn service_payload_without_level(line: &str) -> String {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    static LEVEL: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| Regex::new(r"^(?:\[[^\]]+\]\s*)+").unwrap());
    let level = LEVEL.get_or_init(|| {
        Regex::new(r"(?i)^(?:\[[A-Z]+\]|(?:DEBUG|INFO|WARNING|ERROR|CRITICAL):)\s*").unwrap()
    });
    let payload = prefix.replace(line, "").trim().to_owned();
    level.replace(&payload, "").trim().to_owned()
}

fn service_event_identity(line: &str) -> String {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    static VOLATILE: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| Regex::new(r"^(?:\[[^\]]+\]\s*)+").unwrap());
    let volatile = VOLATILE.get_or_init(|| {
        Regex::new(r"\d{2}:\d{2}:\d{2}\s+-\s+|\[\d{1,7}\]|\b\d{1,3}(?:\.\d{1,3}){3}:\d{1,5}\b")
            .unwrap()
    });
    let payload = prefix.replace(line, "").trim().to_owned();
    volatile.replace_all(&payload, "#").into_owned()
}

fn service_repeat_row(line: &str, count: usize) -> String {
    if count <= 1 {
        return line.to_owned();
    }
    let suffix = format!(" (×{count})");
    let maximum = MAX_TEXT_LOG_CHARS.saturating_sub(suffix.chars().count());
    format!("{}{suffix}", line.chars().take(maximum).collect::<String>())
}

fn split_merged_service_lines(lines: Vec<String>) -> Vec<String> {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    static EMBEDDED: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| Regex::new(r"^(?:\[[^\]]+\]\s*)+").unwrap());
    let embedded = EMBEDDED.get_or_init(|| Regex::new(r"\[\d{4}-\d{2}-\d{2}T[^\]]+\]").unwrap());
    let mut expanded = Vec::new();
    for raw in lines {
        if raw.contains("litellm_route_trace") {
            expanded.push(raw);
            continue;
        }
        let stripped = raw.trim();
        let Some(prefix_match) = prefix.find(stripped) else {
            expanded.push(raw);
            continue;
        };
        let payload = &stripped[prefix_match.end()..];
        let markers: Vec<&str> = embedded
            .find_iter(payload)
            .map(|item| item.as_str())
            .collect();
        if markers.is_empty() {
            expanded.push(raw);
            continue;
        }
        let prefix_text = stripped[..prefix_match.end()].trim();
        let mut last = 0;
        for (index, marker) in embedded.find_iter(payload).enumerate() {
            let part = payload[last..marker.start()].trim();
            if !part.is_empty() {
                let head = if index == 0 {
                    prefix_text
                } else {
                    markers[index - 1]
                };
                expanded.push(format!("{head} {part}"));
            }
            last = marker.end();
        }
        let part = payload[last..].trim();
        if !part.is_empty() {
            let head = markers[markers.len() - 1];
            expanded.push(format!("{head} {part}"));
        }
    }
    expanded
}

fn group_service_lines(lines: Vec<String>) -> Vec<String> {
    static TRACEBACK: OnceLock<Regex> = OnceLock::new();
    static TERMINAL: OnceLock<Regex> = OnceLock::new();
    let traceback =
        TRACEBACK.get_or_init(|| Regex::new(r"(?i)Traceback \(most recent call last\):").unwrap());
    let terminal = TERMINAL.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:[A-Za-z_][\w.]*(?:Error|Exception|Interrupt|Exit)|Error|Exception):\s*",
        )
        .unwrap()
    });
    let mut grouped = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut current_timestamp = String::new();
    let mut in_traceback = false;
    for raw in split_merged_service_lines(lines) {
        let plain = strip_ansi(&raw).trim().to_owned();
        if plain.is_empty() || plain.contains("litellm_route_trace") || is_service_noise(&plain) {
            continue;
        }
        let line = redact_service_text(&plain);
        let timestamp = leading_timestamp(&line);
        let same_timestamp = !current.is_empty()
            && !timestamp.is_empty()
            && !current_timestamp.is_empty()
            && timestamp == current_timestamp;
        let payload = if same_timestamp {
            service_continuation(&line)
        } else {
            line.clone()
        };
        let payload_without_prefix = service_payload_without_level(&payload);
        let continuation = !current.is_empty()
            && in_traceback
            && (timestamp.is_empty()
                || same_timestamp
                || looks_like_traceback_continuation(&payload_without_prefix));
        if continuation {
            current.push(payload);
            if in_traceback && terminal.is_match(&payload_without_prefix) {
                in_traceback = false;
            }
            continue;
        }
        if !current.is_empty() {
            grouped.push(current.join(" | "));
        }
        current = vec![line];
        current_timestamp = timestamp;
        in_traceback = traceback.is_match(&payload_without_prefix);
    }
    if !current.is_empty() {
        grouped.push(current.join(" | "));
    }
    grouped
}

fn collapse_service_repeats(lines: Vec<String>) -> Vec<String> {
    let mut collapsed: Vec<String> = Vec::new();
    let mut bursts: HashMap<String, usize> = HashMap::new();
    let mut counts: Vec<usize> = Vec::new();
    let mut stamps: Vec<Option<f64>> = Vec::new();
    for raw in lines {
        let line = raw.trim().to_owned();
        if line.is_empty() {
            continue;
        }
        let identity = service_event_identity(&line);
        let moment = record_timestamp(&Value::String(line.clone()));
        if let Some(index) = bursts.get(&identity).copied() {
            let last = stamps[index];
            if moment.is_none()
                || last.is_none()
                || (moment.unwrap() - last.unwrap()).abs() <= SERVICE_REPEAT_WINDOW_SECONDS
            {
                counts[index] += 1;
                if moment.is_some() {
                    stamps[index] = moment;
                }
                continue;
            }
        }
        let index = collapsed.len();
        bursts.insert(identity, index);
        collapsed.push(line);
        counts.push(1);
        stamps.push(moment);
    }
    collapsed
        .into_iter()
        .zip(counts)
        .map(|(line, count)| service_repeat_row(&line, count))
        .collect()
}

#[derive(Clone, Default)]
struct DeploymentInfo {
    public_model: String,
    upstream_model: String,
    provider: String,
    api_key_name: String,
    order: String,
}

#[derive(Clone, Default)]
struct RouteModels {
    by_route: HashMap<(String, String, String, String), String>,
    by_prefix: HashMap<(String, String, String), String>,
}

fn scalar_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        _ => String::new(),
    }
}

fn provider_keys(provider: &Value) -> Vec<(String, String, String)> {
    provider
        .get("api_keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|key| {
            let name = scalar_text(key.get("name"));
            let value = scalar_text(key.get("value"));
            if name.is_empty() && value.is_empty() {
                return None;
            }
            Some((scalar_text(key.get("id")), name, value))
        })
        .collect()
}

fn load_configured_deployments(path: &Path) -> HashMap<String, DeploymentInfo> {
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(document) = serde_yaml::from_str::<Value>(&raw) else {
        return HashMap::new();
    };
    let mut providers: Vec<(String, Value)> = Vec::new();
    match document.get("providers") {
        Some(Value::Object(values)) => {
            for (name, value) in values {
                providers.push((name.clone(), value.clone()));
            }
        }
        Some(Value::Array(values)) => {
            for value in values {
                let name = scalar_text(value.get("name"));
                if !name.is_empty() {
                    providers.push((name, value.clone()));
                }
            }
        }
        _ => {}
    }
    let provider_names: Vec<String> = providers.iter().map(|(name, _)| name.clone()).collect();
    let mut configured = HashMap::new();
    let mut rows: Vec<Value> = document
        .get("model_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Ok(disabled) = fs::read_to_string(path.with_extension("disabled-models.yaml"))
        && let Ok(disabled) = serde_yaml::from_str::<Value>(&disabled)
        && let Some(items) = disabled
            .get("disabled_model_list")
            .and_then(Value::as_array)
    {
        rows.extend(items.iter().cloned());
    }
    for row in &rows {
        let info = mapping_value(row.get("model_info"));
        let params = mapping_value(row.get("litellm_params"));
        let deployment_id = scalar_text(info.and_then(|value| value.get("id")));
        if deployment_id.is_empty() {
            continue;
        }
        let public_model = scalar_text(row.get("model_name"));
        let litellm_model = scalar_text(params.and_then(|value| value.get("model")));
        let upstream_model = upstream_model_name(&litellm_model);
        let api_base = scalar_text(params.and_then(|value| value.get("api_base")));
        let api_key = scalar_text(params.and_then(|value| value.get("api_key")));
        let provider_key_id =
            scalar_text(info.and_then(|value| value.get("x-young-router-provider-key-id")));
        let binding = scalar_text(info.and_then(|value| value.get("x-young-router-key-binding")));
        let mut provider = scalar_text(info.and_then(|value| value.get("provider")));
        if provider.is_empty() {
            for (name, value) in &providers {
                let keys = provider_keys(value);
                if (!provider_key_id.is_empty()
                    && keys.iter().any(|(id, _, _)| id == &provider_key_id))
                    || (!api_key.is_empty() && keys.iter().any(|(_, _, key)| key == &api_key))
                    || (!api_base.is_empty() && scalar_text(value.get("api_base")) == api_base)
                {
                    provider = name.clone();
                    break;
                }
            }
        }
        if provider.is_empty() && provider_names.len() == 1 {
            provider = provider_names[0].clone();
        }
        let mut api_key_name = scalar_text(info.and_then(|value| value.get("api_key_name")));
        let provider_entry = providers
            .iter()
            .find(|(name, _)| name == &provider)
            .map(|(_, value)| value);
        if api_key_name.is_empty() && binding != "unbound" && !provider_key_id.is_empty() {
            if let Some(provider_entry) = provider_entry {
                api_key_name = provider_keys(provider_entry)
                    .into_iter()
                    .find(|(id, _, _)| id == &provider_key_id)
                    .map(|(_, name, _)| name)
                    .unwrap_or_default();
            }
        }
        if api_key_name.is_empty() && binding != "unbound" && !api_key.is_empty() {
            let keys = provider_entry.map(provider_keys).unwrap_or_default();
            api_key_name = keys
                .iter()
                .find(|(_, _, key)| key == &api_key)
                .map(|(_, name, _)| name.clone())
                .unwrap_or_else(|| {
                    if provider_entry.is_none() {
                        return "default".into();
                    }
                    let mut base: String = public_model
                        .chars()
                        .map(|character| {
                            if character.is_ascii_alphanumeric()
                                || matches!(character, '_' | '.' | '-')
                            {
                                character
                            } else {
                                '-'
                            }
                        })
                        .collect();
                    while base.contains("--") {
                        base = base.replace("--", "-");
                    }
                    base = base.trim_matches('-').chars().take(40).collect();
                    if base.is_empty() {
                        base = "imported".into();
                    }
                    let used: HashSet<String> =
                        keys.iter().map(|(_, name, _)| name.clone()).collect();
                    if !used.contains(&base) {
                        return base;
                    }
                    let mut suffix = 2;
                    loop {
                        let candidate = format!("{base}-{suffix}");
                        if !used.contains(&candidate) {
                            return candidate;
                        }
                        suffix += 1;
                    }
                });
        }
        let order = {
            let info_order = info.and_then(|value| value.get("order"));
            if info_order
                .is_some_and(|value| !value.is_null() && !scalar_text(Some(value)).is_empty())
            {
                scalar_text(info_order)
            } else {
                let params_order = params.and_then(|value| value.get("order"));
                if params_order.is_some_and(|value| !value.is_null()) {
                    scalar_text(params_order)
                } else {
                    "0".into()
                }
            }
        };
        configured.insert(
            deployment_id,
            DeploymentInfo {
                public_model,
                upstream_model,
                provider,
                api_key_name,
                order,
            },
        );
    }
    configured
}

fn configured_public_models(
    deployments: &HashMap<String, DeploymentInfo>,
) -> HashMap<String, String> {
    deployments
        .iter()
        .filter(|(_, deployment)| !deployment.public_model.is_empty())
        .map(|(id, deployment)| (id.clone(), deployment.public_model.clone()))
        .collect()
}

fn configured_route_models(deployments: &HashMap<String, DeploymentInfo>) -> RouteModels {
    let mut by_route = HashMap::new();
    let mut by_prefix = HashMap::new();
    let mut ambiguous_routes = HashSet::new();
    let mut ambiguous_prefixes = HashSet::new();
    for deployment in deployments.values() {
        if deployment.public_model.is_empty()
            || deployment.provider.is_empty()
            || deployment.upstream_model.is_empty()
        {
            continue;
        }
        let prefix = (
            deployment.provider.to_lowercase(),
            deployment.upstream_model.clone(),
            deployment.api_key_name.clone(),
        );
        let route = (
            prefix.0.clone(),
            prefix.1.clone(),
            prefix.2.clone(),
            normalized_order(&Value::String(deployment.order.clone())),
        );
        if by_route
            .get(&route)
            .is_some_and(|known| known != &deployment.public_model)
        {
            ambiguous_routes.insert(route.clone());
        } else {
            by_route.insert(route, deployment.public_model.clone());
        }
        if by_prefix
            .get(&prefix)
            .is_some_and(|known| known != &deployment.public_model)
        {
            ambiguous_prefixes.insert(prefix.clone());
        } else {
            by_prefix.insert(prefix, deployment.public_model.clone());
        }
    }
    for route in ambiguous_routes {
        by_route.remove(&route);
    }
    for prefix in ambiguous_prefixes {
        by_prefix.remove(&prefix);
    }
    RouteModels {
        by_route,
        by_prefix,
    }
}

fn request_route_identity(record: &Value) -> (String, String, String, String) {
    let route_key = string_value(record.get("route_key"));
    let provider = {
        let value = string_value(record.get("provider"));
        if value.is_empty() {
            route_key_value(&route_key, "provider")
        } else {
            value
        }
    };
    let upstream = {
        let value = string_value(record.get("upstream_model"));
        if value.is_empty() {
            route_key_value(&route_key, "upstream")
        } else {
            value
        }
    };
    let api_key_name = {
        let value = string_value(record.get("api_key_name"));
        if value.is_empty() {
            route_key_value(&route_key, "key")
        } else {
            value
        }
    };
    (
        provider.to_lowercase(),
        upstream_model_name(&upstream),
        api_key_name,
        normalized_order(&Value::String(route_key_value(&route_key, "order"))),
    )
}

fn configured_route_public_model(models: &RouteModels, record: &Value) -> String {
    let (provider, upstream, key, order) = request_route_identity(record);
    models
        .by_route
        .get(&(provider.clone(), upstream.clone(), key.clone(), order))
        .or_else(|| models.by_prefix.get(&(provider, upstream, key)))
        .cloned()
        .unwrap_or_default()
}

fn trace_value(value: Option<&Value>, limit: usize) -> String {
    let rendered = match value {
        None | Some(Value::Null) | Some(Value::Bool(_)) => String::new(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(value)) => redact_text(value),
        Some(Value::Object(values)) => values
            .iter()
            .filter_map(|(key, item)| {
                let text = trace_value(Some(item), 80);
                (!text.is_empty()).then(|| format!("{key}={text}"))
            })
            .collect::<Vec<_>>()
            .join(", "),
        Some(Value::Array(values)) => values
            .iter()
            .map(|item| trace_value(Some(item), 80))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
    };
    rendered.chars().take(limit).collect()
}

fn trace_count(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_array)
        .map_or(Value::Null, |values| Value::from(values.len()))
}

fn trace_bool(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_bool)
        .map_or(Value::Null, |value| Value::String(value.to_string()))
}

fn trace_detail_parts(parts: Vec<(&str, Value, &str)>) -> String {
    parts
        .into_iter()
        .filter_map(|(name, value, suffix)| {
            let text = trace_value(Some(&value), 160);
            (!text.is_empty()).then(|| format!("{name}={text}{suffix}"))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn trace_reason(raw: &Map<String, Value>, exception: Option<&Map<String, Value>>) -> String {
    let selected = first_truthy(&[
        exception.and_then(|value| value.get("reason")),
        raw.get("invalid_reason"),
        raw.get("preemptive_reason"),
        raw.get("reason"),
    ]);
    string_value(selected)
}

fn hedge_trace_status(reason: &str) -> Option<&'static str> {
    match reason {
        "head_hedge_lost" => Some("not_used"),
        "head_hedge_abandoned" => Some("interrupted"),
        _ => None,
    }
}

fn map_value(map: &Map<String, Value>, key: &str) -> Value {
    map.get(key).cloned().unwrap_or(Value::Null)
}

fn map_order_value(
    primary: Option<&Map<String, Value>>,
    primary_key: &str,
    fallback: Option<&Map<String, Value>>,
    fallback_key: &str,
) -> Value {
    match primary.and_then(|map| map.get(primary_key)) {
        Some(value) if !value.is_null() => value.clone(),
        _ => fallback
            .and_then(|map| map.get(fallback_key))
            .cloned()
            .unwrap_or(Value::Null),
    }
}

fn trace_detail(raw: &Map<String, Value>) -> String {
    let event = string_value(raw.get("event"));
    let request = mapping_value(raw.get("request"));
    let interface = request.and_then(|value| mapping_value(value.get("interface")));
    let deployment = mapping_value(raw.get("deployment"));
    let exception = exception_mapping(raw);
    let reason = trace_reason(raw, exception);
    let excluded = trace_count(raw.get("excluded_deployment_ids"));

    if event == "filter_deployments" {
        return trace_detail_parts(vec![
            ("candidates", trace_count(raw.get("after_constraints")), ""),
            ("selected", trace_count(raw.get("selected_candidates")), ""),
            ("excluded", excluded, ""),
        ]);
    }
    if event == "deployment_failover_marked" {
        if hedge_trace_status(&reason).is_some() {
            return trace_detail_parts(vec![("reason", Value::String(reason), "")]);
        }
        let failed_order = first_truthy(&[
            exception.and_then(|value| value.get("failed_deployment_order")),
            raw.get("deployment_order"),
        ])
        .cloned()
        .unwrap_or(Value::Null);
        return trace_detail_parts(vec![
            ("failed_order", failed_order, ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if event == "selected_deployment" {
        let selected_order = map_order_value(deployment, "order", Some(raw), "target_order");
        let protocol = first_truthy(&[
            interface.and_then(|value| value.get("effective_upstream_surface")),
            interface.and_then(|value| value.get("client_surface")),
            interface.and_then(|value| value.get("requested_endpoint")),
        ])
        .cloned()
        .unwrap_or(Value::Null);
        return trace_detail_parts(vec![
            ("order", selected_order, ""),
            ("protocol", protocol, ""),
            (
                "stream",
                trace_bool(interface.and_then(|value| value.get("stream"))),
                "",
            ),
        ]);
    }
    if event == "deployment_success" {
        let served_order = map_order_value(Some(raw), "order", deployment, "order");
        return trace_detail_parts(vec![("order", served_order, "")]);
    }
    if matches!(
        event.as_str(),
        "same_deployment_protocol_fallback_available"
            | "protocol_fallback_cache_hit"
            | "protocol_fallback_success"
            | "protocol_fallback_cache_cleared"
    ) {
        let from_protocol = first_truthy(&[raw.get("failed_surface"), raw.get("from_surface")])
            .cloned()
            .unwrap_or(Value::Null);
        return trace_detail_parts(vec![
            ("from_protocol", from_protocol, ""),
            ("fallback_protocol", map_value(raw, "fallback_surface"), ""),
            ("ttl", map_value(raw, "ttl_seconds"), "s"),
            ("remaining", map_value(raw, "remaining_seconds"), "s"),
        ]);
    }
    if event == "generic_fallback_helper_start" {
        let protocol = first_truthy(&[
            interface.and_then(|value| value.get("effective_upstream_surface")),
            interface.and_then(|value| value.get("client_surface")),
            interface.and_then(|value| value.get("requested_endpoint")),
        ])
        .cloned()
        .unwrap_or(Value::Null);
        return trace_detail_parts(vec![
            ("protocol", protocol, ""),
            (
                "stream",
                trace_bool(interface.and_then(|value| value.get("stream"))),
                "",
            ),
            ("order", map_value(raw, "target_order"), ""),
            ("excluded", excluded, ""),
        ]);
    }
    if event == "browser_compatible_headers_retry_start" {
        return trace_detail_parts(vec![
            ("order", map_value(raw, "target_order"), ""),
            ("excluded", excluded, ""),
        ]);
    }
    if event == "generic_fallback_helper_error" {
        return trace_detail_parts(vec![
            ("retry", map_value(raw, "retry_attempt"), ""),
            ("order", map_value(raw, "target_order"), ""),
            ("excluded", excluded, ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if matches!(
        event.as_str(),
        "dsh_vision_router_fallback_start"
            | "dsh_vision_router_fallback_retry_start"
            | "dsh_vision_router_fallback_error"
    ) {
        return trace_detail_parts(vec![
            ("order", map_value(raw, "target_order"), ""),
            ("excluded", excluded, ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if event == "fallback_deployment_cooldown_filter" {
        return trace_detail_parts(vec![
            ("cooling", trace_count(raw.get("cooldown_deployments")), ""),
            (
                "all_cooled",
                trace_bool(raw.get("cooldown_all_candidates")),
                "",
            ),
        ]);
    }
    if event.starts_with("model_concurrency_queue") {
        let waited = first_truthy(&[raw.get("waited_seconds"), raw.get("wait_seconds")])
            .cloned()
            .unwrap_or(Value::Null);
        return trace_detail_parts(vec![
            ("waited", waited, "s"),
            ("served", trace_bool(raw.get("served")), ""),
            ("cooling", trace_count(raw.get("saturated")), ""),
        ]);
    }
    if event == "next_order_fallback_available" {
        return trace_detail_parts(vec![
            ("failed_order", map_value(raw, "failed_order"), ""),
            ("next_order", map_value(raw, "target_order"), ""),
            ("candidates", trace_count(raw.get("candidates")), ""),
            ("excluded", excluded, ""),
        ]);
    }
    if event == "final_order_fallback_retry_start" {
        return trace_detail_parts(vec![
            ("next_order", map_value(raw, "target_order"), ""),
            ("excluded", excluded, ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if event.starts_with("external_web_search_bridge_chat_tool_") {
        return trace_detail_parts(vec![
            ("phase", map_value(raw, "phase"), ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if event == "external_web_search_bridge_actions_executed" {
        return trace_detail_parts(vec![
            ("round", map_value(raw, "round"), ""),
            ("actions", trace_count(raw.get("actions")), ""),
            ("sources", map_value(raw, "source_url_count"), ""),
            ("evidence", map_value(raw, "evidence_chars"), ""),
        ]);
    }
    if event == "external_web_search_bridge_continuation_start" {
        return trace_detail_parts(vec![
            ("round", map_value(raw, "round"), ""),
            ("queries", trace_count(raw.get("queries")), ""),
            ("evidence", map_value(raw, "evidence_chars"), ""),
            (
                "continuation_evidence",
                map_value(raw, "continuation_evidence_chars"),
                "",
            ),
            ("input", map_value(raw, "continuation_input_chars"), ""),
            (
                "output_limit",
                map_value(raw, "continuation_max_output_tokens"),
                "",
            ),
        ]);
    }
    if event == "external_web_search_bridge_continuation_done" {
        return trace_detail_parts(vec![
            ("round", map_value(raw, "round"), ""),
            ("queries", trace_count(raw.get("queries")), ""),
            ("next_actions", trace_count(raw.get("next_actions")), ""),
            ("next_queries", trace_count(raw.get("next_queries")), ""),
        ]);
    }
    if event == "external_web_search_bridge_continuation_error" {
        return trace_detail_parts(vec![
            ("round", map_value(raw, "round"), ""),
            ("queries", trace_count(raw.get("queries")), ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if event == "external_web_search_bridge_empty_continuation_synthesis" {
        return trace_detail_parts(vec![
            ("round", map_value(raw, "round"), ""),
            ("queries", trace_count(raw.get("queries")), ""),
        ]);
    }
    if matches!(
        event.as_str(),
        "external_web_search_bridge_synthesis_start"
            | "external_web_search_bridge_synthesis_done"
            | "external_web_search_bridge_synthesis_error"
            | "external_web_search_bridge_final_invalid"
    ) {
        return trace_detail_parts(vec![
            ("queries", trace_count(raw.get("queries")), ""),
            ("sources", map_value(raw, "source_url_count"), ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if matches!(
        event.as_str(),
        "external_web_search_bridge_synthesis_chat_start"
            | "external_web_search_bridge_synthesis_chat_done"
    ) {
        return trace_detail_parts(vec![("phase", Value::String("synthesis".into()), "")]);
    }
    if event.starts_with("external_web_search_bridge_") {
        return trace_detail_parts(vec![
            ("phase", map_value(raw, "phase"), ""),
            ("round", map_value(raw, "round"), ""),
            ("queries", trace_count(raw.get("queries")), ""),
            ("sources", map_value(raw, "source_url_count"), ""),
            ("retry", map_value(raw, "retry_attempt"), ""),
            ("max_retries", map_value(raw, "max_retries"), ""),
            ("retry_delay", map_value(raw, "retry_delay_seconds"), "s"),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if event.starts_with("responses_chat_bridge_preemptive") {
        return trace_detail_parts(vec![("reason", Value::String(reason), "")]);
    }
    if event == "responses_chat_bridge_reasoning_replay_repaired" {
        return trace_detail_parts(vec![(
            "calls",
            trace_count(raw.get("repaired_tool_call_ids")),
            "",
        )]);
    }
    if event.starts_with("responses_tool_adapter") {
        let bridge = if reason.is_empty() {
            "function_tools".to_owned()
        } else {
            reason
        };
        return trace_detail_parts(vec![("bridge", Value::String(bridge), "")]);
    }
    if event == "deployment_cooldown_started" {
        let cooldown = first_truthy(&[
            raw.get("cooldown_remaining_seconds"),
            raw.get("cooldown_seconds"),
        ])
        .cloned()
        .unwrap_or(Value::Null);
        return trace_detail_parts(vec![
            ("cooldown", cooldown, "s"),
            ("failures", map_value(raw, "failures"), ""),
            ("threshold", map_value(raw, "failure_threshold"), ""),
            ("reason", Value::String(reason), ""),
        ]);
    }
    if event == "stream_start_timeout" {
        return trace_detail_parts(vec![
            ("timeout", map_value(raw, "start_seconds"), "s"),
            ("buffered", map_value(raw, "buffered_chunks"), ""),
            ("saw_chunk", trace_bool(raw.get("saw_chunk")), ""),
        ]);
    }
    trace_detail_parts(vec![
        ("round", map_value(raw, "round"), ""),
        ("order", map_value(raw, "target_order"), ""),
        ("service_tier", map_value(raw, "service_tier"), ""),
        (
            "cooldown",
            map_value(raw, "cooldown_remaining_seconds"),
            "s",
        ),
        ("reason", Value::String(reason), ""),
    ])
}

fn insert_nonempty(map: &mut Map<String, Value>, key: &str, value: Value) {
    let empty = value.is_null()
        || value.as_str().is_some_and(str::is_empty)
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(Map::is_empty);
    if !empty {
        map.insert(key.to_owned(), value);
    }
}

#[allow(clippy::too_many_arguments)]
fn safe_route_identity(
    route_key: &str,
    deployment_id: &str,
    public_model: &str,
    upstream_model: &str,
    provider: &str,
    order: Option<&Value>,
    surface: Option<&Value>,
    protocol_mode: Option<&Value>,
    configured_public_models: &HashMap<String, String>,
) -> Map<String, Value> {
    let route_public_model = public_model_from_route_key(route_key);
    let deployment_text = deployment_id.trim();
    let configured_public_model = if deployment_text.is_empty() {
        ""
    } else {
        configured_public_models
            .get(deployment_text)
            .map_or("", String::as_str)
    };
    let public = if !configured_public_model.is_empty() {
        configured_public_model.to_owned()
    } else if !route_public_model.is_empty() {
        route_public_model
    } else {
        public_model.trim().to_owned()
    };
    let upstream = {
        let route = route_key_value(route_key, "upstream");
        upstream_model_name(if route.is_empty() {
            upstream_model
        } else {
            &route
        })
    };
    let provider_text = {
        let route = route_key_value(route_key, "provider");
        if route.is_empty() {
            provider.trim().to_owned()
        } else {
            route
        }
    };
    let order_value = {
        let route = route_key_value(route_key, "order");
        if route.is_empty() {
            safe_scalar(order, 160)
        } else {
            safe_scalar(Some(&Value::String(route)), 160)
        }
    };
    let mut result = Map::new();
    insert_nonempty(
        &mut result,
        "deployment_id",
        safe_scalar(Some(&Value::String(deployment_text.to_owned())), 160),
    );
    insert_nonempty(
        &mut result,
        "public_model",
        safe_scalar(Some(&Value::String(public)), 160),
    );
    insert_nonempty(
        &mut result,
        "upstream_model",
        safe_scalar(Some(&Value::String(upstream)), 160),
    );
    insert_nonempty(
        &mut result,
        "provider",
        safe_scalar(Some(&Value::String(provider_text)), 160),
    );
    insert_nonempty(&mut result, "order", order_value);
    insert_nonempty(&mut result, "surface", safe_scalar(surface, 160));
    insert_nonempty(
        &mut result,
        "protocol_mode",
        safe_scalar(protocol_mode, 160),
    );
    result
}

fn safe_route_candidates(
    raw: &Map<String, Value>,
    configured_public_models: &HashMap<String, String>,
) -> Vec<Value> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for field in [
        "candidates",
        "after_constraints",
        "selected_candidates",
        "cooldown_deployments",
    ] {
        let Some(values) = raw.get(field).and_then(Value::as_array) else {
            continue;
        };
        for value in values {
            let Some(value) = value.as_object() else {
                continue;
            };
            let route_key = string_value(value.get("route_key"));
            let deployment_id =
                string_value(first_truthy(&[value.get("id"), value.get("deployment_id")]));
            let public_model = string_value(first_truthy(&[
                value.get("public_model"),
                value.get("model_group"),
            ]));
            let upstream_model = string_value(first_truthy(&[
                value.get("model"),
                value.get("upstream_model"),
            ]));
            let provider = string_value(value.get("provider"));
            let order = value.get("order");
            let identity = safe_route_identity(
                &route_key,
                &deployment_id,
                &public_model,
                &upstream_model,
                &provider,
                order,
                None,
                None,
                configured_public_models,
            );
            if identity.is_empty() {
                continue;
            }
            let key = canonical_json_text(&Value::Object(identity.clone()));
            if !seen.insert(key) {
                continue;
            }
            candidates.push(Value::Object(identity));
            if candidates.len() >= 24 {
                return candidates;
            }
        }
    }
    candidates
}

fn trace_timestamp_value(raw: &Map<String, Value>) -> Option<&Value> {
    LOG_TIME_KEYS
        .iter()
        .find_map(|key| raw.get(*key))
        .filter(|value| !value.is_null() && !value.as_str().is_some_and(str::is_empty))
}

fn safe_route_trace_record(
    raw: &Map<String, Value>,
    configured_public_models: &HashMap<String, String>,
    route_models: &RouteModels,
) -> Map<String, Value> {
    let request = mapping_value(raw.get("request"));
    let deployment = mapping_value(raw.get("deployment"));
    let peer_entry = mapping_value(raw.get("peer_entry"));
    let exception = exception_mapping(raw);
    let selected_route_key = string_value(first_truthy(&[
        raw.get("route_key"),
        deployment.and_then(|value| value.get("route_key")),
        request.and_then(|value| value.get("route_key")),
        peer_entry.and_then(|value| value.get("route_key")),
    ]));
    let selected_deployment_id = string_value(first_truthy(&[
        raw.get("deployment_id"),
        deployment.and_then(|value| value.get("id")),
        request.and_then(|value| value.get("deployment_id")),
        peer_entry.and_then(|value| value.get("id")),
    ]));
    let failed_route_key = string_value(first_truthy(&[
        exception.and_then(|value| value.get("failed_deployment_route_key")),
        exception.and_then(|value| value.get("failed_route_key")),
        raw.get("failed_route_key"),
    ]));
    let failed_deployment_id = string_value(first_truthy(&[
        exception.and_then(|value| value.get("failed_deployment_id")),
        raw.get("failed_deployment_id"),
    ]));
    let route_key = if selected_route_key.is_empty() {
        failed_route_key.clone()
    } else {
        selected_route_key.clone()
    };
    let deployment_id = if selected_deployment_id.is_empty() {
        failed_deployment_id.clone()
    } else {
        selected_deployment_id.clone()
    };
    let route_public_model = public_model_from_route_key(&route_key);
    let mut public_model = route_public_model.clone();
    if public_model.is_empty() {
        public_model = string_value(raw.get("public_model"));
    }
    if public_model.is_empty() {
        public_model = string_value(raw.get("model_group"));
    }
    if public_model.is_empty() {
        public_model = request
            .and_then(|value| value.get("model_group"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
    }
    let mut configured_public_model = if deployment_id.trim().is_empty() {
        String::new()
    } else {
        configured_public_models
            .get(deployment_id.trim())
            .cloned()
            .unwrap_or_default()
    };
    let upstream_model = {
        let route = route_key_value(&route_key, "upstream");
        let route_value = (!route.is_empty()).then_some(Value::String(route));
        let selected = first_truthy(&[
            route_value.as_ref(),
            raw.get("upstream_model"),
            deployment.and_then(|value| value.get("model")),
            request.and_then(|value| value.get("upstream_model")),
            exception.and_then(|value| value.get("upstream_model")),
        ]);
        upstream_model_name(&string_value(selected))
    };
    let provider = {
        let route = route_key_value(&route_key, "provider");
        let candidates = [
            route,
            string_value(raw.get("provider")),
            string_value(deployment.and_then(|value| value.get("provider"))),
            string_value(request.and_then(|value| value.get("provider"))),
            string_value(exception.and_then(|value| value.get("provider"))),
        ];
        candidates
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or_default()
    };
    if configured_public_model.is_empty() {
        let api_key_name = {
            let route = route_key_value(&route_key, "key");
            [
                route,
                string_value(raw.get("api_key_name")),
                string_value(deployment.and_then(|value| value.get("api_key_name"))),
                string_value(request.and_then(|value| value.get("api_key_name"))),
            ]
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or_default()
        };
        let identity = json!({
            "provider": provider,
            "upstream_model": upstream_model,
            "api_key_name": api_key_name,
            "route_key": route_key,
        });
        configured_public_model = configured_route_public_model(route_models, &identity);
    }
    if !configured_public_model.is_empty()
        && (route_public_model.is_empty()
            || matches_upstream_model(
                &route_public_model,
                &route_key_value(&route_key, "upstream"),
            ))
    {
        public_model = configured_public_model;
    }
    let mut status = string_value(first_truthy(&[raw.get("status"), raw.get("result")]));
    let reason = trace_reason(raw, exception);
    if let Some(hedge) = hedge_trace_status(&reason) {
        status = hedge.to_owned();
    } else if status.is_empty()
        && (raw.get("exception").is_some_and(|value| !value.is_null())
            || raw.get("error").is_some_and(|value| !value.is_null()))
    {
        status = "error".into();
    }
    let timestamp = trace_timestamp_value(raw);
    let mut result = Map::new();
    insert_nonempty(&mut result, "timestamp", safe_scalar(timestamp, 160));
    insert_nonempty(&mut result, "event", safe_scalar(raw.get("event"), 160));
    insert_nonempty(
        &mut result,
        "public_model",
        safe_scalar(Some(&Value::String(public_model.clone())), 160),
    );
    insert_nonempty(
        &mut result,
        "upstream_model",
        safe_scalar(Some(&Value::String(upstream_model.clone())), 160),
    );
    insert_nonempty(
        &mut result,
        "provider",
        safe_scalar(Some(&Value::String(provider.clone())), 160),
    );
    insert_nonempty(
        &mut result,
        "status",
        safe_scalar(Some(&Value::String(status)), 160),
    );
    insert_nonempty(
        &mut result,
        "detail",
        safe_scalar(Some(&Value::String(trace_detail(raw))), 260),
    );

    let request_id = string_value(first_truthy(&[
        raw.get("request_id"),
        request.and_then(|value| value.get("request_id")),
    ]));
    let session_id = string_value(first_truthy(&[
        raw.get("session_id"),
        raw.get("session")
            .and_then(Value::as_object)
            .and_then(|value| value.get("id")),
    ]));
    let deployment_order = {
        let first = map_order_value(Some(raw), "deployment_order", deployment, "order");
        if first.is_null() {
            map_order_value(peer_entry, "order", None, "")
        } else {
            first
        }
    };
    let route_identity = if !selected_route_key.is_empty()
        || !selected_deployment_id.is_empty()
        || deployment.is_some_and(|value| !value.is_empty())
        || peer_entry.is_some_and(|value| !value.is_empty())
    {
        let surface = first_truthy(&[
            deployment.and_then(|value| value.get("surface")),
            peer_entry.and_then(|value| value.get("surface")),
        ]);
        let protocol_mode = first_truthy(&[
            deployment.and_then(|value| value.get("upstream_protocol_mode")),
            peer_entry.and_then(|value| value.get("upstream_protocol_mode")),
            request.and_then(|value| value.get("upstream_protocol_mode")),
        ]);
        let identity_upstream = if upstream_model.is_empty() {
            string_value(peer_entry.and_then(|value| value.get("model")))
        } else {
            upstream_model.clone()
        };
        let identity_provider = if provider.is_empty() {
            string_value(peer_entry.and_then(|value| value.get("provider")))
        } else {
            provider.clone()
        };
        safe_route_identity(
            &selected_route_key,
            &selected_deployment_id,
            &public_model,
            &identity_upstream,
            &identity_provider,
            (!deployment_order.is_null()).then_some(&deployment_order),
            surface,
            protocol_mode,
            configured_public_models,
        )
    } else {
        Map::new()
    };
    let failed_identity = if !failed_route_key.is_empty() || !failed_deployment_id.is_empty() {
        let failed_upstream = string_value(exception.and_then(|value| value.get("upstream_model")));
        let failed_provider = string_value(exception.and_then(|value| value.get("provider")));
        let failed_order = exception.and_then(|value| value.get("failed_deployment_order"));
        let failed_surface = exception.and_then(|value| value.get("failed_deployment_surface"));
        safe_route_identity(
            &failed_route_key,
            &failed_deployment_id,
            &public_model,
            &failed_upstream,
            &failed_provider,
            failed_order,
            failed_surface,
            None,
            configured_public_models,
        )
    } else {
        Map::new()
    };
    let candidates = safe_route_candidates(raw, configured_public_models);
    insert_nonempty(
        &mut result,
        "request_id",
        safe_scalar(Some(&Value::String(request_id)), 160),
    );
    insert_nonempty(
        &mut result,
        "session_id",
        safe_scalar(Some(&Value::String(session_id)), 160),
    );
    insert_nonempty(
        &mut result,
        "deployment_id",
        safe_scalar(Some(&Value::String(deployment_id)), 160),
    );
    insert_nonempty(
        &mut result,
        "deployment_order",
        safe_scalar(Some(&deployment_order), 160),
    );
    insert_nonempty(
        &mut result,
        "target_order",
        safe_scalar(raw.get("target_order"), 160),
    );
    insert_nonempty(&mut result, "route", Value::Object(route_identity));
    insert_nonempty(&mut result, "failed_route", Value::Object(failed_identity));
    insert_nonempty(&mut result, "candidate_routes", Value::Array(candidates));

    for key in ["choice", "recovery"] {
        insert_nonempty(&mut result, key, safe_scalar(raw.get(key), 160));
    }
    let event = string_value(raw.get("event"));
    let extra_keys: &[&str] = match event.as_str() {
        "realtime_handshake_failed" | "realtime_session_end" => &[
            "attempts",
            "handshake_ms",
            "first_event_ms",
            "first_audio_ms",
            "duration_ms",
            "error_events",
            "reason",
            "usage",
        ],
        "codex_context_window_elided" => &[
            "window",
            "before",
            "after",
            "image_bytes_before",
            "image_bytes_after",
            "image_pass",
            "before_facts",
            "after_facts",
            "items_before",
            "items_after",
            "truncated",
        ],
        "codex_context_window_shrink_retry" => &[
            "attempt",
            "before",
            "after",
            "target",
            "image_bytes",
            "payload_bytes",
            "refusal",
        ],
        "workbuddy_paid_fallback_start" | "workbuddy_paid_fallback_response" => &[
            "freeId",
            "paidId",
            "free_id",
            "paid_id",
            "account_ref",
            "api_key_name",
            "attempt",
            "attempts",
        ],
        _ => &[],
    };
    for key in extra_keys {
        if let Some(value) = raw.get(*key) {
            insert_nonempty(&mut result, key, safe_public_value(value));
        }
    }
    result
}

fn restate_client_surface(record: &mut Map<String, Value>) {
    let recorded = string_value(record.get("client_surface")).to_lowercase();
    if recorded != "chat" {
        return;
    }
    let call_type = string_value(record.get("call_type")).to_lowercase();
    let named = match call_type.as_str() {
        "messages" | "amessages" | "anthropic" | "anthropic_messages" => "messages",
        "responses" | "aresponses" | "response" => "responses",
        "completion" | "acompletion" | "chat_completion" | "achat_completion" => "chat",
        _ => "",
    };
    if !named.is_empty() && named != "chat" {
        record.insert("client_surface".into(), Value::String(named.into()));
    }
}

fn reported_wait_seconds(value: Option<&Value>) -> Option<Value> {
    let number = match value? {
        Value::Bool(_) | Value::String(_) | Value::Null | Value::Array(_) | Value::Object(_) => {
            return None;
        }
        Value::Number(number) => number,
    };
    let value = number.as_f64()?;
    (value.is_finite() && value >= 0.0).then(|| Value::Number(number.clone()))
}

fn safe_request_record(
    raw: &Map<String, Value>,
    configured_public_models: &HashMap<String, String>,
    route_models: &RouteModels,
) -> Map<String, Value> {
    let mut result = Map::new();
    for key in [
        "ts",
        "timestamp",
        "time",
        "created_at",
        "updated_at",
        "checked_at",
        "heartbeat_at",
        "started_at",
        "first_stream_output_at",
        "request_id",
        "path",
        "status",
        "model_group",
        "public_model",
        "provider",
        "api_key_name",
        "upstream_model",
        "client_surface",
        "upstream_surface",
        "stream",
        "upstream_stream",
        "upstream_format",
        "call_type",
        "duration_ms",
        "token_generation_start_ms",
        "token_generation_end_ms",
        "time_to_first_token_ms",
        "time_to_first_token_source",
        "deployment_order",
        "route_key",
        "routing_state",
        "deployment_id",
        "api_base_host",
        "tool_choice",
        "tool_count",
        "top_level_tool_count",
        "additional_tools_count",
        "response_cost",
        "attempt_call_id",
        "attempt_outcome",
        "hedge_target",
        "internal_attempt",
        "dispatch_mode",
    ] {
        if let Some(value) = raw.get(key) {
            result.insert(key.into(), safe_scalar(Some(value), 160));
        }
    }
    if let Some(session) = mapping_value(raw.get("session")) {
        let mut projected = Map::new();
        for key in ["id", "name", "id_key", "name_key", "id_path", "name_path"] {
            let value = safe_scalar(session.get(key), 180);
            if !value.is_null() && value.as_str() != Some("") {
                projected.insert(key.into(), value);
            }
        }
        if !projected.is_empty() {
            result.insert("session".into(), Value::Object(projected));
        }
    }
    for key in ["tool_types", "tool_names", "tool_origins", "response_types"] {
        let Some(values) = raw.get(key).and_then(Value::as_array) else {
            continue;
        };
        let values = values
            .iter()
            .take(80)
            .filter_map(|value| match safe_scalar(Some(value), 160) {
                Value::String(text) if !text.is_empty() => Some(Value::String(text)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !values.is_empty() {
            result.insert(key.into(), Value::Array(values));
        }
    }
    if let Some(parent) = mapping_value(raw.get("hedge_parent")) {
        result.insert(
            "hedge_parent".into(),
            json!({
                "request_id": safe_scalar(parent.get("request_id"), 160),
                "deployment_id": safe_scalar(parent.get("deployment_id"), 160),
            }),
        );
    }
    for key in [
        "has_image_input",
        "has_image_generation_tool",
        "has_web_search_tool",
        "router_response_cache_hit",
    ] {
        if let Some(value) = raw.get(key).and_then(Value::as_bool) {
            result.insert(key.into(), Value::Bool(value));
        }
    }
    if let Some(queue) = mapping_value(raw.get("queue_wait"))
        && string_value(queue.get("reason")) == "upstream-queued"
    {
        let mut projected = Map::new();
        projected.insert("reason".into(), Value::String("upstream-queued".into()));
        if let Some(delay) = reported_wait_seconds(queue.get("retry_after_seconds")) {
            projected.insert("retry_after_seconds".into(), delay);
        }
        result.insert("queue_wait".into(), Value::Object(projected));
    }
    restate_client_surface(&mut result);

    let route_key = string_value(result.get("route_key"));
    let route_public_model = public_model_from_route_key(&route_key);
    if !route_public_model.is_empty() {
        result.insert(
            "public_model".into(),
            Value::String(route_public_model.clone()),
        );
    }
    let route_upstream = route_key_value(&route_key, "upstream");
    if !route_upstream.is_empty() {
        result.insert(
            "upstream_model".into(),
            safe_scalar(Some(&Value::String(route_upstream)), 160),
        );
    }
    let route_provider = route_key_value(&route_key, "provider");
    if !route_provider.is_empty() {
        result.insert(
            "provider".into(),
            safe_scalar(Some(&Value::String(route_provider)), 160),
        );
    }
    let route_key_name = route_key_value(&route_key, "key");
    if !route_key_name.is_empty() {
        result.insert(
            "api_key_name".into(),
            safe_scalar(Some(&Value::String(route_key_name)), 160),
        );
    }
    if !raw.contains_key("public_model")
        && !raw.contains_key("model_group")
        && string_value(result.get("public_model")).is_empty()
        && let Some(model) = raw.get("model").and_then(Value::as_str)
    {
        result.insert(
            "public_model".into(),
            safe_scalar(Some(&Value::String(model.to_owned())), 160),
        );
    }
    let routing_state_empty = result
        .get("routing_state")
        .is_none_or(|value| value.is_null() || value.as_str() == Some(""));
    let provider = string_value(result.get("provider"));
    let status = string_value(result.get("status")).to_lowercase();
    if routing_state_empty
        && (!route_key.is_empty() || !string_value(result.get("deployment_id")).is_empty())
    {
        result.insert("routing_state".into(), Value::String("selected".into()));
    } else if routing_state_empty
        && route_key.is_empty()
        && provider.is_empty()
        && matches!(status.as_str(), "failure" | "failed" | "error" | "stuck")
    {
        let error_reason = raw
            .get("error")
            .and_then(Value::as_object)
            .and_then(|error| error.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let state = match error_reason {
            "local-gateway-auth-rejected" => "gateway_auth_rejected",
            "no-available-deployment" => "no_available_deployment",
            "model-not-configured" => "model_not_configured",
            _ => "unselected",
        };
        result.insert("routing_state".into(), Value::String(state.into()));
    }
    let deployment_id = raw
        .get("deployment_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let mut configured_public_model = if deployment_id.is_empty() {
        String::new()
    } else {
        configured_public_models
            .get(deployment_id)
            .cloned()
            .unwrap_or_default()
    };
    if configured_public_model.is_empty() {
        configured_public_model =
            configured_route_public_model(route_models, &Value::Object(result.clone()));
    }
    if !configured_public_model.is_empty()
        && (route_public_model.is_empty()
            || matches_upstream_model(
                &route_public_model,
                &string_value(result.get("upstream_model")),
            ))
    {
        result.insert(
            "public_model".into(),
            safe_scalar(Some(&Value::String(configured_public_model)), 160),
        );
    }
    if let Some(usage) = mapping_value(raw.get("usage")) {
        let mut projected = Map::new();
        for (raw_key, projected_key) in [
            ("input_tokens", "input_tokens"),
            ("prompt_tokens", "input_tokens"),
            ("output_tokens", "output_tokens"),
            ("completion_tokens", "output_tokens"),
            ("total_tokens", "total_tokens"),
            ("cache_read_tokens", "cache_read_tokens"),
            ("cache_hit_tokens", "cache_read_tokens"),
            ("cached_tokens", "cache_read_tokens"),
            ("cache_write_tokens", "cache_write_tokens"),
        ] {
            let Some(value) = usage.get(raw_key) else {
                continue;
            };
            let numeric = match value {
                Value::Number(number) => number.as_f64(),
                _ => None,
            };
            let Some(number) = numeric else {
                continue;
            };
            if projected
                .get(projected_key)
                .and_then(Value::as_f64)
                .is_some_and(|known| known >= number)
            {
                continue;
            }
            projected.insert(projected_key.into(), value.clone());
        }
        result.insert("usage".into(), Value::Object(projected));
    }
    match raw.get("error") {
        Some(Value::Object(error)) => {
            let mut projected = Map::new();
            for key in [
                "status_code",
                "code",
                "type",
                "reason",
                "failed_deployment_id",
                "failed_route_key",
                "failed_deployment_order",
            ] {
                insert_nonempty(&mut projected, key, safe_scalar(error.get(key), 260));
            }
            if error.get("local") == Some(&Value::Bool(true)) {
                projected.insert("local".into(), Value::Bool(true));
            }
            if let Some(delay) = reported_wait_seconds(error.get("retry_after_seconds")) {
                projected.insert("retry_after_seconds".into(), delay);
            }
            if projected.is_empty() {
                projected.insert("reason".into(), Value::String("request-failed".into()));
            }
            result.insert("error".into(), Value::Object(projected));
        }
        Some(Value::Null) => {}
        Some(Value::String(value)) if value.is_empty() => {}
        Some(_) => {
            result.insert("error".into(), json!({"reason": "request-failed"}));
        }
        None => {}
    }
    if let Some(aborted) = mapping_value(raw.get("aborted")) {
        let mut projected = Map::new();
        for key in ["reason", "settled_at"] {
            insert_nonempty(&mut projected, key, safe_scalar(aborted.get(key), 160));
        }
        if !projected.is_empty() {
            result.insert("aborted".into(), Value::Object(projected));
        }
    }
    if let Some(late) = mapping_value(raw.get("late_callback")) {
        let mut projected = Map::new();
        for key in ["status", "ts", "attempt_call_id"] {
            insert_nonempty(&mut projected, key, safe_scalar(late.get(key), 180));
        }
        if !projected.is_empty() {
            result.insert("late_callback".into(), Value::Object(projected));
        }
    }
    result
}

fn request_projection_key(record: &Map<String, Value>) -> String {
    let request_id = string_value(record.get("request_id"));
    if request_id.is_empty() {
        return String::new();
    }
    let deployment_id = string_value(record.get("deployment_id"));
    if deployment_id.is_empty() {
        request_id
    } else {
        format!("{request_id}\x1f{deployment_id}")
    }
}

fn request_status(record: &Map<String, Value>) -> String {
    string_value(record.get("status")).to_lowercase()
}

fn collapse_request_records(records: Vec<Value>) -> Vec<Value> {
    let mut projected: HashMap<String, (usize, Map<String, Value>)> = HashMap::new();
    let mut standalone: Vec<(usize, Map<String, Value>)> = Vec::new();
    for (index, record) in records.into_iter().enumerate() {
        let Value::Object(mut value) = record else {
            continue;
        };
        let key = request_projection_key(&value);
        if key.is_empty() {
            standalone.push((index, value));
            continue;
        }
        let incoming_status = request_status(&value);
        if let Some((_, previous)) = projected.get_mut(&key) {
            if !matches!(incoming_status.as_str(), "pending" | "sending") {
                let previous_status = request_status(previous);
                if incoming_status == "stream"
                    && !matches!(previous_status.as_str(), "pending" | "sending" | "stream")
                {
                    continue;
                }
                if matches!(
                    previous_status.as_str(),
                    "failure" | "failed" | "error" | "stuck" | "aborted"
                ) && matches!(incoming_status.as_str(), "success" | "succeeded")
                {
                    let mut late = Map::new();
                    for late_key in ["status", "ts", "attempt_call_id"] {
                        if let Some(item) = value.get(late_key)
                            && !item.is_null()
                            && item.as_str() != Some("")
                        {
                            late.insert(late_key.into(), item.clone());
                        }
                    }
                    previous.insert("late_callback".into(), Value::Object(late));
                    continue;
                }
                for carried in [
                    "internal_attempt",
                    "dispatch_mode",
                    "hedge_parent",
                    "attempt_call_id",
                ] {
                    if let Some(item) = previous.get(carried).cloned() {
                        value.entry(carried.to_owned()).or_insert(item);
                    }
                }
                let previous_outcome = string_value(previous.get("attempt_outcome"));
                if matches!(incoming_status.as_str(), "success" | "succeeded") {
                    if previous_outcome == "fallback_in_flight" {
                        value.insert(
                            "attempt_outcome".into(),
                            Value::String("fallback_winner".into()),
                        );
                    } else if previous_outcome == "hedge_in_flight" {
                        value.insert(
                            "attempt_outcome".into(),
                            Value::String("hedge_winner".into()),
                        );
                    }
                } else if incoming_status == "stream" && !previous_outcome.is_empty() {
                    value
                        .entry("attempt_outcome")
                        .or_insert(Value::String(previous_outcome));
                }
                let existing_index = projected.get(&key).map_or(index, |(existing, _)| *existing);
                projected.insert(key, (existing_index, value));
                continue;
            }
        }
        projected.insert(key, (index, value));
    }
    let mut result: Vec<(usize, Map<String, Value>)> =
        projected.into_values().chain(standalone).collect();
    result.sort_by_key(|(index, _)| *index);
    result
        .into_iter()
        .map(|(_, value)| Value::Object(value))
        .collect()
}

fn close_stale_request_record(record: &mut Map<String, Value>, stale_seconds: f64, now: f64) {
    if stale_seconds <= 0.0 {
        return;
    }
    if !matches!(
        request_status(record).as_str(),
        "pending" | "sending" | "stream"
    ) {
        return;
    }
    let observed = first_truthy(&[
        record.get("ts"),
        record.get("timestamp"),
        record.get("started_at"),
        record.get("updated_at"),
    ])
    .and_then(parse_timestamp_number);
    let Some(observed) = observed else {
        return;
    };
    if now - observed < stale_seconds {
        return;
    }
    record.insert("status".into(), Value::String("aborted".into()));
    record.insert("aborted".into(), json!({"reason": "stale"}));
}

fn mark_parallel_request_attempts(records: &mut Vec<Value>) {
    let mut by_key = HashMap::new();
    for (index, record) in records.iter_mut().enumerate() {
        let Value::Object(record) = record else {
            continue;
        };
        if !matches!(
            request_status(record).as_str(),
            "pending" | "sending" | "stream"
        ) {
            record.remove("queue_wait");
            if matches!(
                string_value(record.get("attempt_outcome")).as_str(),
                "hedge_in_flight" | "fallback_in_flight"
            ) {
                record.remove("attempt_outcome");
            }
        }
        let key = request_projection_key(record);
        if !key.is_empty() {
            by_key.insert(key, index);
        }
    }
    let mut operations = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let Some(parent) = record.get("hedge_parent").and_then(Value::as_object) else {
            continue;
        };
        let parent_key = request_projection_key(parent);
        if parent_key.is_empty() {
            continue;
        }
        let Some(primary_index) = by_key.get(&parent_key).copied() else {
            continue;
        };
        if primary_index == index {
            continue;
        }
        let primary_active = records[primary_index].as_object().is_some_and(|value| {
            matches!(
                request_status(value).as_str(),
                "pending" | "sending" | "stream"
            )
        });
        let current_active = records[index].as_object().is_some_and(|value| {
            matches!(
                request_status(value).as_str(),
                "pending" | "sending" | "stream"
            )
        });
        operations.push((primary_index, index, primary_active && current_active));
    }
    for (primary_index, child_index, both_active) in operations {
        if let Some(primary) = records[primary_index].as_object_mut() {
            primary.insert("hedge_target".into(), Value::Bool(true));
            if both_active {
                primary.insert("parallel_attempt_active".into(), Value::Bool(true));
            }
        }
        if both_active && let Some(child) = records[child_index].as_object_mut() {
            child.insert("parallel_attempt_active".into(), Value::Bool(true));
        }
    }
}

fn project_request_rows(
    rows: Vec<(i64, String)>,
    configured_public_models: &HashMap<String, String>,
    route_models: &RouteModels,
) -> Vec<(i64, Value)> {
    let mut projected = Vec::new();
    for (sequence, line) in rows {
        let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        projected.push((
            sequence,
            Value::Object(safe_request_record(
                &raw,
                configured_public_models,
                route_models,
            )),
        ));
    }
    projected
}

fn whole_seconds(value: Option<&Value>) -> Option<i64> {
    let number = match value? {
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::Null | Value::Array(_) | Value::Object(_) => return None,
        Value::Number(number) => number.as_f64()?,
        Value::String(value) => value.trim().parse::<f64>().ok()?,
    };
    if !number.is_finite() {
        return None;
    }
    let seconds = number.ceil().max(0.0);
    (seconds <= i64::MAX as f64).then_some(seconds as i64)
}

fn recovery_cooldown_seconds(raw: &Map<String, Value>, now: f64) -> Option<i64> {
    if let Some(cooldown_until) = raw.get("cooldown_until").and_then(parse_timestamp_number) {
        return whole_seconds(Some(&Value::Number(
            serde_json::Number::from_f64(cooldown_until - now).unwrap_or_else(|| 0.into()),
        )));
    }
    whole_seconds(raw.get("cooldown_remaining_seconds"))
}

fn recovery_detail(raw: &Map<String, Value>, now: f64) -> String {
    let mut details = Vec::new();
    let attempt = trace_value(raw.get("attempt"), 160);
    if !attempt.is_empty() {
        details.push(format!("attempt={attempt}"));
    }
    if let Some(timeout) = whole_seconds(raw.get("attempt_timeout_seconds")) {
        details.push(format!("timeout={timeout}s"));
    }
    if let Some(cooldown) = recovery_cooldown_seconds(raw, now) {
        details.push(format!("cooldown={cooldown}s"));
    }
    if let Some(retry) = whole_seconds(raw.get("poll_interval_seconds")) {
        details.push(format!("retry={retry}s"));
    }
    if let Some(diagnostic) = mapping_value(raw.get("diagnostic")) {
        let reason = string_value(diagnostic.get("kind"));
        if !reason.is_empty() {
            details.push(format!("reason={reason}"));
        }
    }
    details.join(" · ")
}

fn recovery_candidate(raw: &Map<String, Value>) -> Option<&Map<String, Value>> {
    let candidates = raw.get("cooldown_deployments")?.as_array()?;
    let model_group = string_value(raw.get("model_group"));
    for candidate in candidates {
        let Some(candidate) = candidate.as_object() else {
            continue;
        };
        if public_model_from_route_key(&string_value(candidate.get("route_key"))) == model_group {
            return Some(candidate);
        }
    }
    candidates.iter().find_map(Value::as_object)
}

fn safe_recovery_record(
    raw: &Map<String, Value>,
    deployments: &HashMap<String, DeploymentInfo>,
    now: f64,
) -> Map<String, Value> {
    let request = mapping_value(raw.get("request"));
    let exception = exception_mapping(raw);
    let mut route_key = string_value(first_truthy(&[
        raw.get("route_key"),
        request.and_then(|value| value.get("route_key")),
        exception.and_then(|value| value.get("failed_deployment_route_key")),
        exception.and_then(|value| value.get("failed_route_key")),
    ]));
    let candidate = if route_key.is_empty() {
        recovery_candidate(raw)
    } else {
        None
    };
    if route_key.is_empty() {
        route_key = string_value(candidate.and_then(|value| value.get("route_key")));
    }
    let deployment_id = string_value(first_truthy(&[
        raw.get("deployment_id"),
        request.and_then(|value| value.get("deployment_id")),
        exception.and_then(|value| value.get("failed_deployment_id")),
        candidate.and_then(|value| value.get("id")),
    ]));
    let configured = deployments.get(&deployment_id).cloned().unwrap_or_default();
    let route_public_model = public_model_from_route_key(&route_key);
    let route_upstream_model = route_key_value(&route_key, "upstream");
    let public_model = [
        configured.public_model,
        route_public_model,
        string_value(raw.get("public_model")),
        string_value(raw.get("model_group")),
        string_value(request.and_then(|value| value.get("public_model"))),
        string_value(request.and_then(|value| value.get("model_group"))),
    ]
    .into_iter()
    .find(|value| !value.is_empty())
    .unwrap_or_default();
    let upstream_input = [
        route_upstream_model,
        configured.upstream_model,
        string_value(candidate.and_then(|value| value.get("model"))),
        string_value(raw.get("upstream_model")),
        string_value(request.and_then(|value| value.get("upstream_model"))),
        string_value(exception.and_then(|value| value.get("upstream_model"))),
    ]
    .into_iter()
    .find(|value| !value.is_empty())
    .unwrap_or_default();
    let upstream_model = upstream_model_name(&upstream_input);
    let provider = [
        route_key_value(&route_key, "provider"),
        configured.provider,
        string_value(candidate.and_then(|value| value.get("provider"))),
        string_value(raw.get("provider")),
        string_value(request.and_then(|value| value.get("provider"))),
        string_value(exception.and_then(|value| value.get("provider"))),
    ]
    .into_iter()
    .find(|value| !value.is_empty())
    .unwrap_or_default();
    let api_key_name = [
        route_key_value(&route_key, "key"),
        configured.api_key_name,
        string_value(candidate.and_then(|value| value.get("api_key_name"))),
        string_value(raw.get("api_key_name")),
        string_value(request.and_then(|value| value.get("api_key_name"))),
    ]
    .into_iter()
    .find(|value| !value.is_empty())
    .unwrap_or_default();
    let timestamp = LOG_TIME_KEYS
        .iter()
        .find_map(|key| raw.get(*key))
        .filter(|value| !value.is_null() && !value.as_str().is_some_and(str::is_empty));
    let mut result = Map::new();
    insert_nonempty(&mut result, "timestamp", safe_scalar(timestamp, 160));
    insert_nonempty(
        &mut result,
        "public_model",
        safe_scalar(Some(&Value::String(public_model)), 160),
    );
    insert_nonempty(
        &mut result,
        "upstream_model",
        safe_scalar(Some(&Value::String(upstream_model)), 160),
    );
    insert_nonempty(
        &mut result,
        "provider",
        safe_scalar(Some(&Value::String(provider)), 160),
    );
    insert_nonempty(
        &mut result,
        "api_key_name",
        safe_scalar(Some(&Value::String(api_key_name)), 160),
    );
    insert_nonempty(&mut result, "status", safe_scalar(raw.get("status"), 160));
    insert_nonempty(
        &mut result,
        "detail",
        safe_scalar(Some(&Value::String(recovery_detail(raw, now))), 260),
    );
    result
}

fn int_from_value(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Bool(value)) => i64::from(*value),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(|value| value as i64)
            })
            .unwrap_or(0),
        Some(Value::String(value)) => value.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn safe_cooldown_record(
    raw: &Map<String, Value>,
    deployments: &HashMap<String, DeploymentInfo>,
    remaining_seconds: f64,
    now: f64,
) -> Map<String, Value> {
    let mut merged = raw.clone();
    merged.insert("status".into(), Value::String("cooldown".into()));
    let timestamp = first_truthy(&[
        raw.get("last_failure_at"),
        raw.get("updated_at"),
        raw.get("cooldown_until"),
    ])
    .cloned()
    .unwrap_or(Value::Null);
    merged.insert("timestamp".into(), timestamp);
    let remaining = whole_seconds(Some(&Value::Number(
        serde_json::Number::from_f64(remaining_seconds.max(0.0)).unwrap_or_else(|| 0.into()),
    )))
    .unwrap_or(0);
    merged.insert("cooldown_remaining_seconds".into(), Value::from(remaining));
    let mut projected = safe_recovery_record(&merged, deployments, now);
    let failures = int_from_value(raw.get("failures"));
    let mut details = Vec::new();
    if let Some(detail) = projected.get("detail").and_then(Value::as_str)
        && !detail.is_empty()
    {
        details.push(detail.to_owned());
    }
    if failures > 0 {
        details.push(format!("failures={failures}"));
    }
    if !details.is_empty() {
        projected.insert("detail".into(), Value::String(details.join(" · ")));
    }
    projected
}

fn active_recovery_states(value: Option<&Value>, now: f64) -> Vec<Map<String, Value>> {
    let Some(states) = value.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut active = Vec::new();
    for state in states.values() {
        let Some(state) = state.as_object() else {
            continue;
        };
        let heartbeat = [
            "heartbeat_at",
            "updated_at",
            "timestamp",
            "time",
            "ts",
            "created_at",
            "checked_at",
            "started_at",
        ]
        .iter()
        .find_map(|key| state.get(*key).and_then(parse_timestamp_number));
        let Some(heartbeat) = heartbeat else {
            continue;
        };
        if now - heartbeat > RECOVERY_HEARTBEAT_TTL_SECONDS {
            continue;
        }
        active.push(state.clone());
    }
    active
}

fn active_cooldown_states(value: Option<&Value>, now: f64) -> Vec<(String, Map<String, Value>)> {
    let Some(states) = value.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut active = Vec::new();
    for (key, state) in states {
        let Some(state) = state.as_object() else {
            continue;
        };
        let cooldown_until = match state.get("cooldown_until") {
            None | Some(Value::Null) => 0.0,
            Some(Value::Bool(value)) => f64::from(u8::from(*value)),
            Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
            Some(Value::String(value)) => value.trim().parse::<f64>().unwrap_or(0.0),
            _ => continue,
        };
        if cooldown_until > now {
            active.push((key.clone(), state.clone()));
        }
    }
    active
}

fn route_trace_records(
    lines: Vec<String>,
    deployments: &HashMap<String, DeploymentInfo>,
    limit: usize,
) -> Vec<Value> {
    let configured_public = configured_public_models(deployments);
    let route_models = configured_route_models(deployments);
    let mut records = Vec::new();
    for line in lines.into_iter().rev() {
        if records.len() == limit {
            break;
        }
        let Some((_, payload)) = line.split_once("litellm_route_trace ") else {
            continue;
        };
        let Ok(Value::Object(mut parsed)) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if trace_timestamp_value(&parsed).is_none() {
            let timestamp = leading_timestamp(&line);
            if !timestamp.is_empty() {
                parsed.insert("timestamp".into(), Value::String(timestamp));
            }
        }
        let record = safe_route_trace_record(&parsed, &configured_public, &route_models);
        if !record.is_empty() {
            records.push(Value::Object(record));
        }
    }
    records.reverse();
    records
}

fn fit_view_records(mut value: Value) -> Value {
    let records = value
        .get("records")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if records.is_empty() {
        return value;
    }
    let encoded = serde_json::to_vec(&value).unwrap_or_default();
    if encoded.len() <= MAX_VIEW_BYTES {
        return value;
    }
    let Some(metadata) = value.as_object_mut() else {
        return value;
    };
    let Some(Value::Array(records)) = metadata.insert("records".into(), Value::Array(Vec::new()))
    else {
        return value;
    };
    let metadata_size = serde_json::to_vec(&value).map_or(0, |bytes| bytes.len());
    let budget = MAX_VIEW_BYTES
        .saturating_sub(metadata_size)
        .saturating_sub(2);
    let mut selected = Vec::new();
    let mut used = 0usize;
    for record in records.into_iter().rev() {
        let record_size = serde_json::to_vec(&record).map_or(usize::MAX, |bytes| bytes.len());
        let extra = record_size + usize::from(!selected.is_empty());
        if used.saturating_add(extra) > budget {
            break;
        }
        selected.push(record);
        used += extra;
    }
    selected.reverse();
    let line_count = selected.len();
    if let Some(metadata) = value.as_object_mut() {
        metadata.insert("records".into(), Value::Array(selected));
        metadata.insert("line_count".into(), Value::from(line_count));
    }
    value
}

fn empty_log(tab: &str, filter: &str, limit: usize, paused: bool) -> Value {
    json!({
        "tab": tab,
        "available": false,
        "paused": paused,
        "line_count": 0,
        "records": [],
        "filter": filter,
        "limit": limit,
    })
}

fn request_page_rows(limit: usize, page_rows: usize) -> usize {
    let selected = if page_rows == 0 {
        REQUEST_PAGE_ROWS
    } else {
        page_rows
    };
    selected.max(1).min(limit)
}

fn cursor_value(cursor: &SourceCursor) -> Value {
    match cursor {
        SourceCursor::Missing => json!(["file", null, null, 0, 0]),
        SourceCursor::File {
            dev,
            ino,
            mtime_ns,
            size,
        } => json!(["file", dev, ino, mtime_ns.to_string(), size]),
        SourceCursor::Records { seq, count } => json!(["records", seq, count]),
        SourceCursor::State { recovery, cooldown } => json!(["state", recovery, cooldown]),
    }
}

fn store_error() -> Failure {
    ("logs_unavailable", "Log source is unavailable")
}

impl Activity {
    pub(super) fn record_builtin(&self, tab: &'static str, mut record: Value) {
        match tab {
            "requests" => {
                if !record
                    .as_object()
                    .is_some_and(|object| LOG_TIME_KEYS.iter().any(|key| object.contains_key(*key)))
                {
                    if let Some(object) = record.as_object_mut() {
                        object.insert("time".into(), Value::String(now_iso()));
                    }
                }
                if let Ok(encoded) = serde_json::to_string(&record) {
                    let _ = crate::runtime_store::append_record(
                        &self.requests_log,
                        &encoded,
                        crate::runtime_store::DEFAULT_RECORD_RETENTION,
                    );
                }
            }
            "route-trace" => {
                let Some(object) = record.as_object_mut() else {
                    return;
                };
                if object.get("event").and_then(Value::as_str)
                    != Some("video_json_serialization_retry")
                    && !object.contains_key("model_group")
                    && !object.contains_key("public_model")
                    && let Some(model) = object.get("model").cloned()
                {
                    object.insert("model_group".into(), model);
                }
                let timestamp = trace_timestamp_value(object)
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string())
                    })
                    .unwrap_or_else(now_iso);
                let payload = Value::Object(object.clone()).to_string();
                let line = format!("[{timestamp}] litellm_route_trace {payload}\n");
                let settings = self.refresh_runtime_settings();
                let _ = crate::log_rotation::append_bounded_log(
                    &self.service_log,
                    line.as_bytes(),
                    settings.log_max_bytes,
                    settings.backup_segments,
                );
            }
            _ => {}
        }
    }

    fn tab_state(&self, session: &LogSession, tab: &'static str) -> TabState {
        let tabs = session.tabs.lock().unwrap();
        let value = tabs.get(tab).cloned().unwrap_or_default();
        TabState {
            filter: value.filter.clone(),
            time_zone: value.time_zone,
            limit: self.line_limit(&value),
            page_rows: value.page_rows,
            paused: value.paused,
            cleared: value.cleared,
            clear_cursor: value.clear_cursor.clone(),
            source_signature: value.source_signature.clone(),
            last_log: value.last_log.clone(),
        }
    }

    fn store_builtin_log(
        &self,
        session: &LogSession,
        tab: &'static str,
        log: Value,
        signature: Option<Value>,
        update_signature: bool,
    ) {
        let mut tabs = session.tabs.lock().unwrap();
        let entry = tabs.entry(tab).or_default();
        let changed = entry.last_log.as_deref().map_or_else(
            || empty_log(tab, "", DEFAULT_LOG_LIMIT, false) != log,
            |previous| previous != &log,
        );
        if changed {
            entry.revision += 1;
            entry.available = log["available"] == true;
            entry.line_count = log["line_count"].as_u64().unwrap_or(0) as usize;
        }
        if changed || entry.last_log.is_none() {
            entry.last_log = Some(std::sync::Arc::new(log));
        }
        if update_signature {
            entry.source_signature = signature;
        }
    }

    pub(super) fn view_builtin(
        &self,
        session: &LogSession,
        tab: &'static str,
        params: &Value,
        time_zone: Option<chrono_tz::Tz>,
    ) -> Result<Value, Failure> {
        let now = Instant::now();
        {
            let mut tabs = session.tabs.lock().unwrap();
            let entry = tabs.entry(tab).or_default();
            if entry.time_zone != time_zone {
                entry.time_zone = time_zone;
                entry.source_signature = None;
                entry.revision += 1;
            }
            if entry.last_view_at.is_some_and(|last| {
                now.duration_since(last).as_secs_f64() > PAGE_IDLE_RESET_SECONDS
            }) && entry.page_rows > 0
            {
                entry.page_rows = 0;
                entry.source_signature = None;
            }
            entry.last_view_at = Some(now);
        }
        self.refresh_builtin(session, tab, false)?;
        let known = params.get("revision").and_then(Value::as_u64);
        let (revision, changed, log) = {
            let tabs = session.tabs.lock().unwrap();
            let entry = tabs.get(tab);
            let revision = entry.map_or(0, |entry| entry.revision);
            let changed = known != Some(revision);
            let log = if changed {
                entry.and_then(|entry| entry.last_log.clone())
            } else {
                None
            };
            (revision, changed, log)
        };
        Ok(json!({
            "changed": changed,
            "revision": revision,
            "log": log.as_deref(),
        }))
    }

    fn refresh_builtin(
        &self,
        session: &LogSession,
        tab: &'static str,
        force: bool,
    ) -> Result<(), Failure> {
        let state = self.tab_state(session, tab);
        if state.paused {
            let mut log = state
                .last_log
                .as_deref()
                .cloned()
                .unwrap_or_else(|| empty_log(tab, &state.filter, state.limit, true));
            if let Some(object) = log.as_object_mut() {
                object.insert("paused".into(), Value::Bool(true));
                object.insert("filter".into(), Value::String(state.filter.clone()));
                if state.cleared {
                    object.insert("records".into(), Value::Array(Vec::new()));
                    object.insert("line_count".into(), Value::from(0));
                }
            }
            let log = fit_view_records(safe_public_value(&log));
            self.store_builtin_log(session, tab, log, None, false);
            return Ok(());
        }
        let signature = self.log_source_signature(tab, &state)?;
        if !force && state.source_signature.as_ref() == Some(&signature) {
            return Ok(());
        }
        let (available, records, page_rows, has_older) = self.read_log_records(tab, &state)?;
        let mut log = json!({
            "tab": tab,
            "available": available,
            "paused": state.paused,
            "line_count": records.len(),
            "records": records,
            "filter": state.filter,
            "limit": state.limit,
        });
        if tab == "requests" {
            if let Some(object) = log.as_object_mut() {
                object.insert("page_rows".into(), Value::from(page_rows));
                object.insert("has_older".into(), Value::Bool(has_older));
            }
        }
        let log = fit_view_records(safe_public_value(&log));
        self.store_builtin_log(session, tab, log, Some(signature), true);
        Ok(())
    }

    pub(super) fn builtin_metadata(&self, session: &LogSession, tab: &str) -> Value {
        let tabs = session.tabs.lock().unwrap();
        let entry = tabs.get(tab).cloned().unwrap_or_default();
        let limit = self.line_limit(&entry);
        drop(tabs);
        let mut value = entry
            .last_log
            .as_deref()
            .and_then(Value::as_object)
            .map_or_else(
                || empty_log(tab, &entry.filter, limit, entry.paused),
                |fields| {
                    Value::Object(
                        fields
                            .iter()
                            .filter(|(key, _)| *key != "records")
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect(),
                    )
                },
            );
        if let Some(object) = value.as_object_mut() {
            object.remove("records");
            object.insert("filter".into(), Value::String(entry.filter.clone()));
            object.insert("limit".into(), Value::from(limit));
            object.insert("paused".into(), Value::Bool(entry.paused));
            object.insert("available".into(), Value::Bool(entry.available));
            object.insert("line_count".into(), Value::from(entry.line_count));
        }
        value
    }

    fn source_cursor(&self, tab: &str, path: Option<&Path>) -> Result<SourceCursor, Failure> {
        match tab {
            "requests" => {
                let seq = crate::runtime_store::latest_record_seq(&self.requests_log)
                    .map_err(|_| store_error())?;
                let count = crate::runtime_store::record_count_for(&self.requests_log)
                    .map_err(|_| store_error())?;
                Ok(SourceCursor::Records { seq, count })
            }
            "recovery" => {
                let recovery = crate::runtime_store::document_version(&self.recovery_path)
                    .map_err(|_| store_error())?;
                let cooldown = crate::runtime_store::document_version(&self.cooldowns_path)
                    .map_err(|_| store_error())?;
                Ok(SourceCursor::State { recovery, cooldown })
            }
            _ => {
                let path = path.ok_or_else(store_error)?;
                Ok(file_cursor(path)?.source_cursor())
            }
        }
    }

    fn log_source_signature(&self, tab: &str, state: &TabState) -> Result<Value, Failure> {
        match tab {
            "requests" => {
                let seq = crate::runtime_store::latest_record_seq(&self.requests_log)
                    .map_err(|_| store_error())?;
                let count = crate::runtime_store::record_count_for(&self.requests_log)
                    .map_err(|_| store_error())?;
                let page_rows = request_page_rows(state.limit, state.page_rows);
                Ok(json!([
                    "records",
                    seq,
                    count,
                    state.filter,
                    state.limit,
                    page_rows,
                    state.cleared
                ]))
            }
            "recovery" => {
                let recovery = crate::runtime_store::document_version(&self.recovery_path)
                    .map_err(|_| store_error())?;
                let cooldown = crate::runtime_store::document_version(&self.cooldowns_path)
                    .map_err(|_| store_error())?;
                Ok(json!([
                    "state",
                    recovery,
                    cooldown,
                    epoch() as i64,
                    state.filter,
                    state.limit,
                    state.cleared
                ]))
            }
            "route-trace" => {
                let previous = self.previous_path(&self.service_log);
                let previous_cursor = file_cursor(&previous)?.source_cursor();
                let current_cursor = file_cursor(&self.service_log)?.source_cursor();
                Ok(json!([
                    cursor_value(&previous_cursor),
                    cursor_value(&current_cursor),
                    state.filter,
                    state.limit,
                    state.cleared
                ]))
            }
            _ => {
                let path = if tab == "service" {
                    &self.service_log
                } else {
                    &self.actions_log
                };
                let (mtime_ns, size) = metadata_stamp(path);
                Ok(json!([
                    mtime_ns.to_string(),
                    size,
                    state.filter,
                    state.limit,
                    state.cleared
                ]))
            }
        }
    }

    fn requests_records(&self, state: &TabState) -> Result<Vec<Value>, Failure> {
        let config_path = self.config_path.lock().unwrap().clone();
        let signature = configuration_signature(&config_path);
        let deployments = load_configured_deployments(&config_path);
        let configured_public = configured_public_models(&deployments);
        let route_models = configured_route_models(&deployments);
        let latest = crate::runtime_store::latest_record_seq(&self.requests_log)
            .map_err(|_| store_error())?;
        let cleared_seq = if state.cleared {
            match state.clear_cursor {
                Some(SourceCursor::Records { seq, .. }) => seq,
                _ => 0,
            }
        } else {
            0
        };
        let line_limit = state.limit;
        let page_rows = request_page_rows(line_limit, state.page_rows);
        let window = (page_rows * 2).max(400);
        let cached = self.request_tail.lock().unwrap().take();
        if let Some(tail) = cached.filter(|tail| {
            tail.signature == signature
                && tail.page_rows <= page_rows
                && tail.cleared_seq == cleared_seq
                && cleared_seq <= tail.seq
                && tail.seq <= latest
        }) {
            let mut entries = tail.entries;
            let mut oldest_seq = tail.oldest_seq;
            let cached_seq = tail.seq;
            let cached_page_rows = tail.page_rows;
            if page_rows > cached_page_rows && (cleared_seq == 0 || oldest_seq > cleared_seq) {
                let limit = window.saturating_sub(entries.len()).max(1);
                let older =
                    crate::runtime_store::record_rows_before(&self.requests_log, oldest_seq, limit)
                        .map_err(|_| store_error())?;
                if !older.is_empty() {
                    let projected = project_request_rows(older, &configured_public, &route_models);
                    entries.splice(0..0, projected);
                }
            }
            if latest > cached_seq {
                let limit = (latest - cached_seq).max(window as i64) as usize;
                let appended =
                    crate::runtime_store::record_rows_after(&self.requests_log, cached_seq, limit)
                        .map_err(|_| store_error())?;
                entries.extend(project_request_rows(
                    appended,
                    &configured_public,
                    &route_models,
                ));
            }
            if entries.len() > window {
                entries.drain(0..entries.len() - window);
            }
            oldest_seq = entries
                .first()
                .map_or(if cleared_seq > 0 { cleared_seq } else { 0 }, |entry| {
                    entry.0
                });
            let next = RequestTail {
                signature,
                seq: latest,
                page_rows,
                cleared_seq,
                oldest_seq,
                entries: entries.clone(),
            };
            *self.request_tail.lock().unwrap() = Some(next);
            return Ok(entries.into_iter().map(|(_, record)| record).collect());
        }
        let page_rows = page_rows.min(line_limit);
        let window = (page_rows * 2).max(400);
        let rows = if cleared_seq > 0 {
            crate::runtime_store::record_rows_after(&self.requests_log, cleared_seq, window)
                .map_err(|_| store_error())?
        } else {
            crate::runtime_store::read_record_rows(&self.requests_log, window)
                .map_err(|_| store_error())?
        };
        let mut entries = project_request_rows(rows, &configured_public, &route_models);
        if entries.len() > window {
            entries.drain(0..entries.len() - window);
        }
        let oldest_seq = entries
            .first()
            .map_or(if cleared_seq > 0 { cleared_seq } else { 0 }, |entry| {
                entry.0
            });
        let next = RequestTail {
            signature,
            seq: latest,
            page_rows,
            cleared_seq,
            oldest_seq,
            entries: entries.clone(),
        };
        *self.request_tail.lock().unwrap() = Some(next);
        Ok(entries.into_iter().map(|(_, record)| record).collect())
    }

    fn has_older_requests(&self, state: &TabState) -> Result<bool, Failure> {
        let cleared_seq = if state.cleared {
            match state.clear_cursor {
                Some(SourceCursor::Records { seq, .. }) => seq,
                _ => 0,
            }
        } else {
            0
        };
        let oldest = self
            .request_tail
            .lock()
            .unwrap()
            .as_ref()
            .map(|tail| tail.oldest_seq)
            .unwrap_or(0);
        if oldest <= cleared_seq {
            return Ok(false);
        }
        crate::runtime_store::has_records_before(&self.requests_log, oldest)
            .map_err(|_| store_error())
    }

    fn lines_for_cleared_file(
        &self,
        state: &TabState,
        path: &Path,
        line_limit: Option<usize>,
        all_lines: bool,
    ) -> Result<Vec<String>, Failure> {
        let Some(SourceCursor::File {
            dev: baseline_dev,
            ino: baseline_ino,
            mtime_ns: baseline_mtime,
            size: baseline_size,
        }) = state.clear_cursor.clone()
        else {
            return read_bounded_file(
                path,
                MAX_READ_BYTES,
                if all_lines { None } else { line_limit },
            );
        };
        let current = file_cursor(path)?;
        if !current.valid {
            return Ok(Vec::new());
        }
        if current.dev != baseline_dev
            || current.ino != baseline_ino
            || current.size < baseline_size
        {
            return read_bounded_file(
                path,
                MAX_READ_BYTES,
                if all_lines { None } else { line_limit },
            );
        }
        if current.size == baseline_size && current.mtime_ns == baseline_mtime {
            return Ok(Vec::new());
        }
        if current.size == baseline_size {
            return read_bounded_file(
                path,
                MAX_READ_BYTES,
                if all_lines { None } else { line_limit },
            );
        }
        read_lines_since(
            path,
            baseline_size,
            MAX_READ_BYTES,
            if all_lines { None } else { line_limit },
        )
    }

    fn route_trace_view(&self, state: &TabState) -> Result<(bool, Vec<Value>), Failure> {
        let line_limit = state.limit;
        let config_path = self.config_path.lock().unwrap().clone();
        let signature = configuration_signature(&config_path);
        let deployments = load_configured_deployments(&config_path);
        let cursor = file_cursor(&self.service_log)?;
        let key = json!([
            self.service_log.to_string_lossy(),
            line_limit,
            signature.value(),
            if state.cleared {
                state
                    .clear_cursor
                    .as_ref()
                    .map(cursor_value)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        ]);
        let cached = self.trace_tail.lock().unwrap().take();
        let mut records = if let Some(tail) = cached
            && !state.cleared
            && tail.key == key
            && cursor.valid
            && tail.dev == cursor.dev
            && tail.ino == cursor.ino
            && tail.offset <= cursor.size
        {
            let mut records = tail.records;
            let mut offset = tail.offset;
            if cursor.size > offset {
                let (lines, updated) =
                    read_appended_lines(&self.service_log, offset, MAX_READ_BYTES)?;
                offset = updated;
                records.extend(route_trace_records(lines, &deployments, line_limit));
                records.drain(..records.len().saturating_sub(line_limit));
            }
            let next = TraceTail {
                key,
                dev: cursor.dev,
                ino: cursor.ino,
                offset,
                records: records.clone(),
            };
            *self.trace_tail.lock().unwrap() = Some(next);
            records
        } else {
            let lines = if state.cleared {
                self.lines_for_cleared_file(state, &self.service_log, None, true)?
            } else {
                read_current_and_previous_lines(&self.service_log, MAX_READ_BYTES)?
            };
            let records = route_trace_records(lines, &deployments, line_limit);
            let next = TraceTail {
                key,
                dev: cursor.dev,
                ino: cursor.ino,
                offset: if cursor.valid { cursor.size } else { 0 },
                records: records.clone(),
            };
            *self.trace_tail.lock().unwrap() = Some(next);
            records
        };
        let needle = state.filter.trim().to_lowercase();
        if !needle.is_empty() {
            records.retain(|record| {
                record_matches_filter(record, &needle, "route-trace", state.time_zone)
            });
        }
        let available = self.service_log.exists() || self.previous_path(&self.service_log).exists();
        let mut records = sort_records_by_time(records);
        if records.len() > line_limit {
            records = records[records.len() - line_limit..].to_vec();
        }
        Ok((available, records))
    }

    fn recovery_records(&self, state: &TabState) -> Result<(bool, Vec<Value>), Failure> {
        let available = crate::runtime_store::has_document(&self.recovery_path)
            .map_err(|_| store_error())?
            || crate::runtime_store::has_document(&self.cooldowns_path)
                .map_err(|_| store_error())?;
        let current_cursor = self.source_cursor("recovery", None)?;
        if state.cleared && state.clear_cursor.as_ref() == Some(&current_cursor) {
            return Ok((available, Vec::new()));
        }
        let recovery_payload =
            crate::runtime_store::read_document(&self.recovery_path).map_err(|_| store_error())?;
        let cooldown_payload =
            crate::runtime_store::read_document(&self.cooldowns_path).map_err(|_| store_error())?;
        let config_path = self.config_path.lock().unwrap().clone();
        let deployments = load_configured_deployments(&config_path);
        let now = epoch();
        let mut records = Vec::new();
        for value in active_recovery_states(recovery_payload.get("recoveries"), now) {
            let projected = safe_recovery_record(&value, &deployments, now);
            if !projected.is_empty() {
                records.push(Value::Object(projected));
            }
        }
        for (_, value) in active_cooldown_states(cooldown_payload.get("cooldowns"), now) {
            let remaining = value
                .get("cooldown_until")
                .and_then(parse_timestamp_number)
                .map_or(0.0, |until| (until - now).max(0.0));
            let projected = safe_cooldown_record(&value, &deployments, remaining, now);
            if !projected.is_empty() {
                records.push(Value::Object(projected));
            }
        }
        let needle = state.filter.trim().to_lowercase();
        if !needle.is_empty() {
            records.retain(|record| {
                record_matches_filter(record, &needle, "recovery", state.time_zone)
            });
        }
        let mut records = sort_records_by_time(records);
        if records.len() > state.limit {
            records = records[records.len() - state.limit..].to_vec();
        }
        Ok((available, records))
    }

    fn read_log_records(
        &self,
        tab: &str,
        state: &TabState,
    ) -> Result<(bool, Vec<Value>, usize, bool), Failure> {
        match tab {
            "requests" => {
                let available = crate::runtime_store::has_records(&self.requests_log)
                    .map_err(|_| store_error())?;
                let mut records = self.requests_records(state)?;
                let mut records = collapse_request_records(records.drain(..).collect());
                let stale_seconds = self.refresh_runtime_settings().stale_seconds;
                if stale_seconds > 0.0 {
                    let now = epoch();
                    for record in &mut records {
                        if let Some(record) = record.as_object_mut() {
                            close_stale_request_record(record, stale_seconds, now);
                        }
                    }
                }
                mark_parallel_request_attempts(&mut records);
                let needle = state.filter.trim().to_lowercase();
                if !needle.is_empty() {
                    records.retain(|record| {
                        record_matches_filter(record, &needle, "requests", state.time_zone)
                    });
                }
                let mut records = sort_records_by_time(records);
                let page_rows = request_page_rows(state.limit, state.page_rows);
                if records.len() > page_rows {
                    records = records[records.len() - page_rows..].to_vec();
                }
                let has_older = self.has_older_requests(state)?;
                Ok((available, records, page_rows, has_older))
            }
            "route-trace" => {
                let (available, records) = self.route_trace_view(state)?;
                Ok((available, records, state.limit, false))
            }
            "recovery" => {
                let (available, records) = self.recovery_records(state)?;
                Ok((available, records, state.limit, false))
            }
            "service" => {
                let line_limit = state.limit.saturating_mul(4).min(MAX_LOG_LINES);
                let lines = if state.cleared {
                    self.lines_for_cleared_file(state, &self.service_log, Some(line_limit), false)?
                } else {
                    read_bounded_file(&self.service_log, MAX_READ_BYTES, Some(line_limit))?
                };
                let lines = collapse_service_repeats(group_service_lines(lines));
                let needle = state.filter.trim().to_lowercase();
                let mut records: Vec<Value> = lines
                    .into_iter()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| Value::String(line.chars().take(MAX_TEXT_LOG_CHARS).collect()))
                    .filter(|record| {
                        needle.is_empty()
                            || record_matches_filter(record, &needle, "service", state.time_zone)
                    })
                    .collect();
                let mut records = sort_records_by_time(records.drain(..).collect());
                if records.len() > state.limit {
                    records = records[records.len() - state.limit..].to_vec();
                }
                Ok((self.service_log.exists(), records, state.limit, false))
            }
            "actions" => {
                let lines = if state.cleared {
                    self.lines_for_cleared_file(state, &self.actions_log, Some(state.limit), false)?
                } else {
                    read_bounded_file(&self.actions_log, MAX_READ_BYTES, Some(state.limit))?
                };
                let needle = state.filter.trim().to_lowercase();
                let mut records: Vec<Value> = lines
                    .into_iter()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| Value::String(redact_service_text(&strip_ansi(&line))))
                    .filter(|record| {
                        needle.is_empty()
                            || record_matches_filter(record, &needle, "actions", state.time_zone)
                    })
                    .collect();
                let mut records = sort_records_by_time(records.drain(..).collect());
                if records.len() > state.limit {
                    records = records[records.len() - state.limit..].to_vec();
                }
                Ok((self.actions_log.exists(), records, state.limit, false))
            }
            _ => Ok((false, Vec::new(), state.limit, false)),
        }
    }

    fn write_menu_action(&self, action: &str) -> Result<(), Failure> {
        let valid = if let Some(tab) = action.strip_prefix("open-logs?tab=") {
            LOG_TABS.contains(&tab)
        } else {
            MENU_ACTIONS.contains(&action)
        };
        if !valid {
            return Err(("invalid_action", "Menu action is invalid"));
        }
        let settings = self.refresh_runtime_settings();
        let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let line = format!("[{stamp}] [INFO] {action}\n");
        crate::log_rotation::append_bounded_log(
            &self.actions_log,
            line.as_bytes(),
            settings.log_max_bytes,
            settings.backup_segments,
        )
        .map_err(|_| store_error())
    }

    pub(crate) fn recovery_summary(&self) -> Value {
        let recovery = crate::runtime_store::read_document(&self.recovery_path).unwrap_or_default();
        let cooldowns =
            crate::runtime_store::read_document(&self.cooldowns_path).unwrap_or_default();
        let now = epoch();
        let recovering = active_recovery_states(recovery.get("recoveries"), now).len();
        let cooldown = active_cooldown_states(cooldowns.get("cooldowns"), now).len();
        json!({
            "summary": format!("{recovering} recovering / {cooldown} cooldown"),
            "recovering": recovering,
            "cooldown": cooldown,
        })
    }

    pub(crate) fn reset_transient_routing_state(&self) -> Result<(), Failure> {
        for path in [&self.recovery_path, &self.cooldowns_path] {
            crate::runtime_store::delete_document(path).map_err(|_| {
                (
                    "service_error",
                    "Transient routing state could not be reset",
                )
            })?;
        }
        Ok(())
    }

    fn clear_recovery_documents(&self) -> Result<(), Failure> {
        fn clear(path: &Path, key: &str) -> Result<(), Failure> {
            crate::runtime_store::update_document(path, |payload| {
                payload.insert("schema_version".into(), Value::from(1));
                payload.insert(key.into(), json!({}));
            })
            .map(|_| ())
            .map_err(|_| store_error())
        }
        clear(&self.recovery_path, "recoveries")?;
        clear(&self.cooldowns_path, "cooldowns")
    }

    pub(super) fn dispatch_builtin(
        &self,
        session: &LogSession,
        operation: &str,
        payload: &Value,
        tab: &'static str,
    ) -> Result<Value, Failure> {
        if matches!(
            operation,
            "set_time_range"
                | "load_more"
                | "online_usage_more"
                | "next_page"
                | "previous_page"
                | "first_page"
                | "last_page"
                | "goto_page"
                | "set_page_rows"
        ) {
            return Err(("logs_unavailable", "Log tab is invalid"));
        }
        let filter = match payload.get("filter").or_else(|| payload.get("query")) {
            Some(Value::String(value)) => Some(value.clone()),
            Some(_) => return Err(("invalid_filter", "Log filter is invalid")),
            None => None,
        };
        let mut clear_cursor = None;
        match operation {
            "set_filter" | "filter" => {
                if filter
                    .as_ref()
                    .is_some_and(|value| value.chars().count() > MAX_FILTER_CHARS)
                {
                    return Err(("invalid_filter", "Log filter is invalid"));
                }
            }
            "set_limit" | "limit" => {
                payload
                    .get("limit")
                    .and_then(Value::as_u64)
                    .filter(|limit| (1..=MAX_LOG_LINES as u64).contains(limit))
                    .ok_or(("invalid_limit", "Log line limit is invalid"))?;
            }
            "pause" | "resume" | "refresh" | "reload" | "refresh_online_usage" => {}
            "clear" => {
                let path = match tab {
                    "service" => Some(self.service_log.as_path()),
                    "actions" => Some(self.actions_log.as_path()),
                    "route-trace" => Some(self.service_log.as_path()),
                    _ => None,
                };
                clear_cursor = Some(self.source_cursor(tab, path)?);
            }
            "load_older" | "older" => {
                if tab != "requests" {
                    return Err(("logs_unavailable", "Log tab is invalid"));
                }
            }
            "clear_recovery_and_cooldowns" => {
                if tab != "recovery" {
                    return Err(("logs_unavailable", "Log tab is invalid"));
                }
                self.clear_recovery_documents().map_err(|_| {
                    (
                        "logs_unavailable",
                        "Recovery and cooldown state could not be cleared",
                    )
                })?;
            }
            "record_menu_action" => {
                if tab != "actions" {
                    return Err(("logs_unavailable", "Log tab is invalid"));
                }
                let action = payload
                    .get("menu_action")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.write_menu_action(action)?;
            }
            _ => return Err(("invalid_action", "Log action is unavailable")),
        }

        {
            let mut tabs = session.tabs.lock().unwrap();
            let entry = tabs.entry(tab).or_default();
            match operation {
                "set_filter" | "filter" => {
                    entry.filter = filter.unwrap_or_default().trim().to_owned();
                    entry.cleared = false;
                    entry.clear_cursor = None;
                }
                "set_limit" | "limit" => {
                    entry.limit = payload["limit"]
                        .as_u64()
                        .unwrap_or(DEFAULT_LOG_LIMIT as u64)
                        as usize;
                    entry.cleared = false;
                    entry.clear_cursor = None;
                    entry.page_rows = 0;
                }
                "pause" => entry.paused = true,
                "resume" => {
                    entry.paused = false;
                    entry.cleared = false;
                    entry.clear_cursor = None;
                }
                "clear" => {
                    entry.cleared = true;
                    entry.clear_cursor = clear_cursor;
                    entry.page_rows = 0;
                }
                "load_older" | "older" => {
                    let limit = self.line_limit(entry);
                    let current = request_page_rows(limit, entry.page_rows);
                    entry.page_rows = (current + REQUEST_PAGE_ROWS).min(limit);
                }
                "clear_recovery_and_cooldowns" => {
                    entry.cleared = false;
                    entry.clear_cursor = None;
                }
                "refresh" | "reload" | "refresh_online_usage" => {
                    entry.cleared = false;
                    entry.clear_cursor = None;
                }
                "record_menu_action" => {}
                _ => unreachable!(),
            }
            entry.source_signature = None;
        }
        session.revision.fetch_add(1, Ordering::Relaxed);
        self.refresh_builtin(session, tab, true)?;
        Ok(json!({"revision": session.revision.load(Ordering::Relaxed)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(raw: Value) -> Map<String, Value> {
        safe_route_trace_record(
            raw.as_object().unwrap(),
            &HashMap::new(),
            &RouteModels::default(),
        )
    }

    #[test]
    fn route_identity_keeps_terminal_slashes_and_empty_prefix_tails() {
        let route_key =
            "model=public/name/ / provider=provider-a / upstream=openai/vendor/model/ / key=team";
        assert_eq!(route_key_value(route_key, "model"), "public/name/");
        assert_eq!(
            route_key_value(route_key, "upstream"),
            "openai/vendor/model/"
        );
        assert_eq!(public_model_from_route_key(route_key), "public/name/");
        assert_eq!(upstream_model_name("openai/"), "openai/");
        assert_eq!(upstream_model_name("openai/vendor/model/"), "vendor/model/");

        let parsed = trace(json!({
            "event": "selected_deployment",
            "model_group": "fallback-name",
            "route_key": route_key,
            "deployment": {"id": "d1"}
        }));
        assert_eq!(parsed["public_model"], "public/name/");
        assert_eq!(parsed["route"]["upstream_model"], "vendor/model/");
    }

    #[test]
    fn redaction_handles_original_credential_key_value_url_and_path_forms() {
        let secret = "sk-synthetic-log-secret";
        let redacted = redact_text(&format!(
            "token=plain-token password: plain-password api_key=plain-key ANTHROPIC_AUTH_TOKEN=plain-auth Bearer {secret} failed at /Users/someone/private/config.yaml https://user:pass@example.test/v1?token=query-secret&ok=1"
        ));
        assert!(!redacted.contains("plain-token"));
        assert!(!redacted.contains("plain-password"));
        assert!(!redacted.contains("plain-key"));
        assert!(!redacted.contains("plain-auth"));
        assert!(!redacted.contains(secret));
        assert!(!redacted.contains("query-secret"));
        assert!(!redacted.contains("/Users/someone"));
        assert!(redacted.contains("token=configured"));
        assert!(redacted.contains("password: configured"));
        assert!(redacted.contains("api_key=configured"));
        assert!(redacted.contains("ANTHROPIC_AUTH_TOKEN=configured"));
        assert!(redacted.contains("<private-path>"));
        assert!(redacted.contains("ok=1"));
        assert!(!is_secret_key("token_generation_start_ms"));
        assert!(!is_secret_key("token_generation_end_ms"));
    }

    #[test]
    fn route_trace_detail_projects_the_original_event_families() {
        let cases = [
            (
                json!({"event":"filter_deployments","after_constraints":[{},{}]}),
                "candidates=2",
            ),
            (
                json!({"event":"next_order_fallback_available","failed_order":1,"target_order":2,"candidates":[{},{}],"excluded_deployment_ids":["a"]}),
                "failed_order=1 · next_order=2 · candidates=2 · excluded=1",
            ),
            (
                json!({"event":"deployment_failover_marked","exception":{"failed_deployment_order":0.08,"reason":"upstream-compatible-bad-request"}}),
                "failed_order=0.08 · reason=upstream-compatible-bad-request",
            ),
            (
                json!({"event":"generic_fallback_helper_start","request":{"interface":{"client_surface":"responses","stream":true}}}),
                "protocol=responses · stream=true",
            ),
            (
                json!({"event":"external_web_search_bridge_empty_continuation_synthesis","round":2,"queries":["private"]}),
                "round=2 · queries=1",
            ),
            (
                json!({"event":"external_web_search_bridge_synthesis_done","queries":["a","b"],"source_url_count":3,"response_preview":"private"}),
                "queries=2 · sources=3",
            ),
            (
                json!({"event":"external_web_search_bridge_synthesis_chat_start","request":{"preview":"private"}}),
                "phase=synthesis",
            ),
            (
                json!({"event":"external_web_search_bridge_model_retry","phase":"synthesis","retry_attempt":2,"max_retries":3,"retry_delay_seconds":1.5,"exception":{"reason":"upstream-network-connectivity"}}),
                "phase=synthesis · retry=2 · max_retries=3 · retry_delay=1.5s · reason=upstream-network-connectivity",
            ),
            (
                json!({"event":"responses_chat_bridge_reasoning_replay_repaired","repaired_tool_call_ids":["a","b"]}),
                "calls=2",
            ),
            (
                json!({"event":"responses_tool_adapter_start","preemptive_reason":"client_tools_need_responses_tool_adapter"}),
                "bridge=client_tools_need_responses_tool_adapter",
            ),
            (
                json!({"event":"deployment_cooldown_started","cooldown_remaining_seconds":45,"failures":2,"failure_threshold":3,"reason":"upstream-status-500"}),
                "cooldown=45s · failures=2 · threshold=3 · reason=upstream-status-500",
            ),
            (
                json!({"event":"stream_start_timeout","start_seconds":30,"buffered_chunks":4,"saw_chunk":false}),
                "timeout=30s · buffered=4 · saw_chunk=false",
            ),
            (
                json!({"event":"same_deployment_protocol_fallback_available","failed_surface":"chat","fallback_surface":"responses","ttl_seconds":600,"remaining_seconds":599}),
                "from_protocol=chat · fallback_protocol=responses · ttl=600s · remaining=599s",
            ),
            (
                json!({"event":"model_concurrency_queue_waiting","waited_seconds":1.5,"served":true,"saturated":["a"]}),
                "waited=1.5s · served=true · cooling=1",
            ),
        ];
        for (raw, expected) in cases {
            let projected = trace(raw);
            assert_eq!(projected["detail"], expected, "{projected:?}");
        }
    }

    #[test]
    fn route_trace_hedge_statuses_and_failed_only_route_match_the_original() {
        let lost = trace(
            json!({"event":"deployment_failover_marked","exception":{"reason":"head_hedge_lost","failed_deployment_order":2}}),
        );
        assert_eq!(lost["status"], "not_used");
        assert_eq!(lost["detail"], "reason=head_hedge_lost");
        let abandoned = trace(
            json!({"event":"deployment_failover_marked","exception":{"reason":"head_hedge_abandoned","failed_deployment_order":2}}),
        );
        assert_eq!(abandoned["status"], "interrupted");
        let timeout = trace(
            json!({"event":"deployment_failover_marked","exception":{"reason":"stream_start_timeout","failed_deployment_order":2}}),
        );
        assert_eq!(timeout["status"], "error");
        assert_eq!(
            timeout["detail"],
            "failed_order=2 · reason=stream_start_timeout"
        );
        let failed_only = trace(json!({
            "event":"deployment_failover_marked",
            "exception":{"failed_deployment_id":"deployment-a","failed_deployment_route_key":"model=public-chat / provider=provider-a / upstream=openai/one"}
        }));
        assert!(!failed_only.contains_key("route"));
        assert_eq!(failed_only["failed_route"]["deployment_id"], "deployment-a");
    }

    #[test]
    fn route_trace_wire_comes_only_from_the_attempt_surface() {
        let route_key = "model=public-chat / provider=provider-a / upstream=openai/upstream-chat / host=provider.example / key=team / order=0.1";
        let payload = json!({
            "timestamp":"2026-08-01T04:10:11Z",
            "event":"selected_deployment",
            "request_id":"req-1",
            "model_group":"public-chat",
            "deployment_id":"deployment-a",
            "order":0.1,
            "route_key":route_key,
            "deployment":{
                "id":"deployment-a","provider":"provider-a","model":"openai/upstream-chat","order":0.1,"route_key":route_key,
                "upstream_url_surface":"openai/chat","upstream_protocol_mode":"fallback","surface":"openai/responses"
            }
        });
        let with_surface = trace(payload);
        assert_eq!(with_surface["route"]["surface"], "openai/responses");
        assert_eq!(with_surface["route"]["protocol_mode"], "fallback");

        let without_surface = trace(json!({
            "timestamp":"2026-08-01T04:10:11Z","event":"selected_deployment","request_id":"req-1","model_group":"public-chat","deployment_id":"deployment-a","route_key":route_key,
            "deployment":{"id":"deployment-a","provider":"provider-a","model":"openai/upstream-chat","route_key":route_key,"upstream_url_surface":"openai/chat","upstream_protocol_mode":"fallback"}
        }));
        assert!(
            !without_surface["route"]
                .as_object()
                .unwrap()
                .contains_key("surface")
        );
        assert_eq!(without_surface["route"]["protocol_mode"], "fallback");
    }

    #[test]
    fn route_trace_filter_reads_mode_and_filter_runs_before_the_limit() {
        let records = vec![
            json!({"timestamp":"2026-08-01T04:10:11Z","public_model":"older","detail":"stream=true"}),
            json!({"timestamp":"2026-08-01T04:10:12Z","public_model":"middle","detail":"stream=false"}),
            json!({"timestamp":"2026-08-01T04:10:13Z","public_model":"newer","detail":"stream=true"}),
        ];
        assert!(record_matches_filter(
            &records[0],
            "流式",
            "route-trace",
            None
        ));
        assert!(!record_matches_filter(
            &records[1],
            "流式",
            "route-trace",
            None
        ));
        assert!(record_matches_filter(
            &records[1],
            "非流式",
            "route-trace",
            None
        ));
        assert!(!record_matches_filter(
            &records[0],
            "流",
            "route-trace",
            None
        ));
    }

    #[test]
    fn log_filter_matches_the_timestamp_in_the_reader_timezone() {
        let zone = Some(chrono_tz::Asia::Shanghai);
        let repeated = json!({"ts": 1798457014, "model":"route-1798457014"});
        assert!(matches_log_text(&repeated, "route-1798457014", zone));
        let nested =
            json!({"ts":"2026-12-28T11:23:34Z", "aborted":{"settled_at":"2026-12-28T11:23:34Z"}});
        assert!(!matches_log_text(&nested, "11:23:34", zone));
        let record = json!({"ts":"2026-12-28T11:23:34.238Z","model":"Claude"});
        for needle in ["claude", "19:23:34", "12-28 19:23:34", "2026-12-28 19:23"] {
            assert!(
                record_matches_filter(&record, needle, "requests", zone),
                "{needle}"
            );
        }
        assert!(!record_matches_filter(
            &record, "11:23:34", "requests", zone
        ));
        let streamed = json!({
            "ts": "2026-12-29T00:10:48.631+0800",
            "first_stream_output_at": "2026-12-28T16:09:46.517Z"
        });
        assert!(matches_log_text(&streamed, "12-29 00:10:48", zone));
        assert!(matches_log_text(&streamed, "12-29 00:09:46", zone));
        assert!(!matches_log_text(&streamed, "16:09:46", zone));
        assert!(!matches_log_text(&streamed, "12-28", zone));
        let line = json!("[2026-12-28T16:23:34Z] started");
        assert!(record_matches_filter(&line, "12-29 00:23", "service", zone));
        assert!(!record_matches_filter(&line, "12-28", "service", zone));
        let ny = Some(chrono_tz::America::New_York);
        for (utc, clock) in [
            ("2026-07-01T12:00:00Z", "08:00"),
            ("2026-01-01T12:00:00Z", "07:00"),
        ] {
            assert!(record_matches_filter(
                &json!({"timestamp":utc}),
                clock,
                "requests",
                ny
            ));
        }
    }

    #[test]
    fn request_epoch_milliseconds_sort_and_prompt_completion_usage_are_canonicalized() {
        let route_models = RouteModels::default();
        let newer = safe_request_record(
            json!({"timestamp":1_800_000_001_000_i64,"request_id":"newer","status":"success","usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}).as_object().unwrap(),
            &HashMap::new(),
            &route_models,
        );
        let older = safe_request_record(
            json!({"timestamp":1_800_000_000_i64,"request_id":"older","status":"success"})
                .as_object()
                .unwrap(),
            &HashMap::new(),
            &route_models,
        );
        assert_eq!(newer["usage"]["input_tokens"], 11);
        assert_eq!(newer["usage"]["output_tokens"], 7);
        assert_eq!(newer["usage"]["total_tokens"], 18);
        let sorted = sort_records_by_time(vec![Value::Object(newer), Value::Object(older)]);
        assert_eq!(sorted[0]["request_id"], "older");
        assert_eq!(sorted[1]["request_id"], "newer");
    }

    #[test]
    fn request_generation_window_survives_public_log_projection() {
        let record = safe_request_record(
            json!({
                "status": "success",
                "token_generation_start_ms": 4829,
                "token_generation_end_ms": 6083
            })
            .as_object()
            .unwrap(),
            &HashMap::new(),
            &RouteModels::default(),
        );
        let public = safe_public_value(&Value::Object(record));
        assert_eq!(public["token_generation_start_ms"], 4829);
        assert_eq!(public["token_generation_end_ms"], 6083);
    }

    #[test]
    fn service_traceback_quoted_timestamp_is_not_split_and_long_repeat_stays_bounded() {
        let lines = vec![
            "[2026-08-01T04:10:11Z] litellm_route_trace {\"event\":\"probe\",\"preview\":\"[2026-08-01T04:10:11Z] text\",\"timestamp\":\"2026-08-01T04:10:11Z\"}".to_owned(),
            "[2026-08-01T04:10:12Z] INFO: Started server process [7]".to_owned(),
            format!("[2026-08-01T04:10:13Z] INFO: {}", "x".repeat(900)),
            format!("[2026-08-01T04:10:14Z] INFO: {}", "x".repeat(900)),
        ];
        let grouped = collapse_service_repeats(group_service_lines(lines));
        assert_eq!(grouped.len(), 2);
        assert_eq!(
            grouped[0],
            "[2026-08-01T04:10:12Z] INFO: Started server process [7]"
        );
        assert!(grouped[1].ends_with(" (×2)"));
        assert!(grouped[1].chars().count() <= MAX_TEXT_LOG_CHARS);
    }

    #[test]
    fn runtime_settings_invalid_document_falls_back_to_defaults_and_accepts_stale_zero() {
        let parsed = parse_runtime_settings(
            "YOUNG_ROUTER_LOG_VIEW_LIMIT=100\nYOUNG_ROUTER_LOG_REQUEST_STALE_SECONDS=60\n",
        )
        .unwrap();
        assert_eq!(parsed.0, 100);
        assert_eq!(parsed.1, 60.0);
        let parsed = parse_runtime_settings("YOUNG_ROUTER_LOG_REQUEST_STALE_SECONDS=0\n").unwrap();
        assert_eq!(parsed.1, 0.0);
        assert!(parse_runtime_settings("YOUNG_ROUTER_LOG_BACKUP_SEGMENTS=99\n").is_none());
        assert!(parse_runtime_settings("YOUNG_ROUTER_LOG_MAX_BYTES=1024\n").is_none());
    }

    #[test]
    fn service_ansi_sequences_are_removed_before_the_row_is_stored() {
        let grouped = group_service_lines(vec![
            "[2026-08-01T04:10:11Z] \x1b[92mLiteLLM Proxy:WARNING\x1b[0m: safe detail".into(),
        ]);
        let records = collapse_service_repeats(grouped);
        assert_eq!(
            records,
            vec!["[2026-08-01T04:10:11Z] LiteLLM Proxy:WARNING: safe detail"]
        );
    }

    #[test]
    fn trace_tail_counts_valid_events_and_keeps_append_order() {
        let event = |name: &str| {
            format!(
                "litellm_route_trace {}",
                json!({
                    "timestamp": "2026-08-01T04:10:13Z", "event": "selected_deployment", "model_group": name
                })
            )
        };
        let lines = vec![
            event("older"),
            event("middle"),
            "ordinary".into(),
            event("newest"),
            "litellm_route_trace {".into(),
        ];
        let rows = route_trace_records(lines, &HashMap::new(), 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["public_model"], "middle");
        assert_eq!(rows[1]["public_model"], "newest");
    }

    #[test]
    fn route_trace_filters_before_the_limit_and_service_ignores_previous_segment() {
        let root = tempfile::tempdir().unwrap();
        let previous = root.path().join("server.log.1");
        let current = root.path().join("server.log");
        fs::write(
            &previous,
            format!(
                "litellm_route_trace {}\nordinary service output\n",
                json!({"timestamp":"2026-08-01T04:10:11Z","event":"selected_deployment","model_group":"older-chat"})
            ),
        )
        .unwrap();
        fs::write(
            &current,
            format!(
                "litellm_route_trace {}\nlitellm_route_trace {}\nservice current only\n",
                json!({"timestamp":"2026-08-01T04:10:12Z","event":"selected_deployment","model_group":"middle-chat"}),
                json!({"timestamp":"2026-08-01T04:10:13Z","event":"selected_deployment","model_group":"newer-chat"})
            ),
        )
        .unwrap();
        let activity = Activity::new(root.path());
        let session = LogSession::default();
        activity
            .dispatch(
                &session,
                &json!({
                    "type": "logs.set_limit",
                    "payload": {"tab": "route-trace", "limit": 2}
                }),
            )
            .unwrap();
        let models = activity
            .view(&session, &json!({"tab":"route-trace"}))
            .unwrap()["log"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["public_model"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(models, ["middle-chat", "newer-chat"]);

        let service =
            activity.view(&session, &json!({"tab":"service"})).unwrap()["log"]["records"].clone();
        assert_eq!(service.as_array().unwrap().len(), 1);
        assert_eq!(service[0], "service current only");
    }
}

#[cfg(test)]
mod routing_state_tests {
    use super::*;

    #[test]
    fn request_log_routing_state_classifies_pre_route_failures() {
        let route_models = RouteModels::default();
        for (reason, expected) in [
            ("local-gateway-auth-rejected", "gateway_auth_rejected"),
            ("no-available-deployment", "no_available_deployment"),
            ("model-not-configured", "model_not_configured"),
            ("other", "unselected"),
        ] {
            let record = safe_request_record(
                json!({"status":"failure","error":{"reason":reason}})
                    .as_object()
                    .unwrap(),
                &HashMap::new(),
                &route_models,
            );
            assert_eq!(record["routing_state"], expected, "{reason}");
        }
        let record = safe_request_record(
            json!({"status":"failure","route_key":"model=Probe","error":{"reason":"local-gateway-auth-rejected"}})
                .as_object()
                .unwrap(),
            &HashMap::new(),
            &route_models,
        );
        assert_eq!(record["routing_state"], "selected");
    }
}
